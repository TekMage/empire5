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
// Ported from: src/lib/commands/march.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Thomas Ruschak, 1992
//    Ken Stevens, 1995

// "march" command — march land units along a route.
//
// Usage: march UNIT-SPEC ROUTE
//
// UNIT-SPEC: a land unit uid ("3"), a uid range ("0-5"), a comma list,
//   "*" for all owned units, "~" for units with no army assigned, or a
//   single letter naming an army (see 'info army').
// ROUTE: either a direction string (e.g. "uujnb") using chars from
//        geo::DIRCH, or a destination "X,Y" (player-relative) which
//        triggers pathfinding.
//
// Mobility cost per step comes from the reference formula: terrain cost at the
// sector's efficiency, discounted by its road (or rail, for a train), then
// scaled by the unit's speed and tech.  See lnd_mobcost() in subs/lndsub.rs.
// A unit with ship != -1 is considered loaded and cannot march.

use empire_db::{sectors, land_units};
use empire_types::coords::Coord;
use empire_types::land_chr::LandChr;
use empire_types::sector::MobType;
use crate::subs::geo::{DIROFF, DIRCH, DIR_FIRST, DIR_LAST, x_norm, y_norm, dir_from_char};
use crate::subs::pathfind::find_path_costed;
use crate::subs::lndsub::{land_spec_matches, lnd_mobcost, lnd_mobtype, lnd_sweep_and_check_mines};
use empire_db::{news, relations};
use empire_db::relations::Relation;
use empire_types::news::NewsVerb;
use rand::SeedableRng;
use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.splitn(2, ' ').collect();
    if parts.len() < 2 {
        return "a Usage: march UNIT-SPEC ROUTE\n".to_string();
    }
    let unit_spec = parts[0].trim();
    let route_str = parts[1].trim();

    // Load matching land units
    let all_units = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a database error: {e}\n"),
    };

    let mut out = String::new();
    let mut processed = 0u32;

    for mut unit in all_units {
        // Ownership check
        if unit.own != ctx.cnum && !ctx.is_deity {
            continue;
        }
        if unit.own == 0 {
            continue;
        }
        // UID/army filter
        if !land_spec_matches(unit_spec, &unit) {
            continue;
        }
        // Cannot march while riding another unit
        if unit.carried_by_land >= 0 {
            out.push_str(&format!(
                "1 Unit {} is loaded on land unit {} -- cannot march\n",
                unit.uid, unit.carried_by_land,
            ));
            continue;
        }
        // Cannot march if loaded on a ship
        if unit.ship >= 0 {
            out.push_str(&format!(
                "1 Unit {} is loaded on ship {} -- cannot march\n",
                unit.uid, unit.ship,
            ));
            continue;
        }

        processed += 1;

        // What a step costs depends on the unit: its speed and tech scale the
        // terrain cost, and a train needs rails to move at all.
        let Some(lchr) = LandChr::for_type(unit.land_type as usize) else {
            out.push_str(&format!(
                "1 Unit {}: unknown unit type {}\n",
                unit.uid, unit.land_type,
            ));
            continue;
        };
        let mobtype = lnd_mobtype(lchr);

        // Build direction list from route
        let directions = match build_route(route_str, unit.x, unit.y, mobtype, ctx).await {
            Ok(d) => d,
            Err(msg) => {
                out.push_str(&format!("1 Unit {}: {}\n", unit.uid, msg));
                continue;
            }
        };

        if directions.is_empty() {
            out.push_str(&format!(
                "1 Unit {} at {} — already at destination\n",
                unit.uid,
                ctx.format_xy(unit.x, unit.y),
            ));
            continue;
        }

        // March each step.  Mobility accumulates as a fraction and is only
        // written back truncated, matching the reference's double `llp->mobil`
        // cast to `(int)` on every step.
        let mut mob = unit.mobil as f64;
        let mut path_taken: Vec<char> = Vec::new();
        for dir_idx in directions {
            if mob <= 0.0 {
                out.push_str(&format!(
                    "1 Unit {} ran out of mobility at {}\n",
                    unit.uid,
                    ctx.format_xy(unit.x, unit.y),
                ));
                break;
            }

            let (ddx, ddy) = DIROFF[dir_idx as usize];
            let nx = x_norm(unit.x + ddx, ctx.world_x);
            let ny = y_norm(unit.y + ddy, ctx.world_y);

            // Load destination sector
            let dest_sect = match sectors::get_at(ctx.db, nx, ny).await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    out.push_str(&format!(
                        "1 Unit {}: sector {} does not exist\n",
                        unit.uid,
                        ctx.format_xy(nx, ny),
                    ));
                    break;
                }
                Err(e) => {
                    out.push_str(&format!("1 Unit {}: db error: {e}\n", unit.uid));
                    break;
                }
            };

            // Terrain decides both whether the unit can enter and what the
            // step costs.  A negative cost covers sea, sanctuary, wasteland
            // and a train with no rails — the same -1.0 sentinel the reference
            // uses, so no separate sea check is needed.
            let step_cost = lnd_mobcost(&unit, lchr, &dest_sect);
            if step_cost < 0.0 {
                out.push_str(&format!(
                    "1 Unit {}: can't go to {}\n",
                    unit.uid,
                    ctx.format_xy(nx, ny),
                ));
                break;
            }

            // Stop at enemy-owned sectors
            if dest_sect.own != 0
                && dest_sect.own != ctx.cnum
                && !ctx.is_deity
            {
                // In the full game this would trigger combat; for now we stop.
                out.push_str(&format!(
                    "1 Unit {}: {} is enemy territory -- march stopped\n",
                    unit.uid,
                    ctx.format_xy(nx, ny),
                ));
                break;
            }

            // Pay for the step.  The reference lets mobility go negative and
            // stops on the next iteration rather than refusing the move.
            mob -= step_cost;
            unit.mobil = mob.clamp(-128.0, 127.0) as i8;
            unit.x = nx;
            unit.y = ny;
            // Fortification is lost as soon as a unit moves.  ref: lnd_mar_put
            unit.harden = 0;
            path_taken.push(DIRCH[dir_idx as usize]);

            // Engineers sweep, then the unit may hit a land mine.  Mines
            // laid by you or an ally don't trouble you.  ref: lnd_mar_gauntlet()
            if dest_sect.mines > 0 {
                let old = dest_sect.old_own;
                let allied = old == unit.own
                    || (old != 0
                        && relations::get(ctx.db, old, unit.own).await.ok() == Some(Relation::Allied));
                let mut sect = dest_sect.clone();
                let mut rng = rand::rngs::StdRng::from_entropy();
                let o = lnd_sweep_and_check_mines(
                    &mut unit, lchr, &mut sect, allied,
                    ctx.config.rates.land_mob_max as f64, &mut rng,
                );
                mob = unit.mobil as f64;
                let at = ctx.format_xy(nx, ny);
                for line in &o.log {
                    out.push_str(&format!("1 Unit {} at {at}: {line}\n", unit.uid));
                }
                if o.sect_changed {
                    let _ = sectors::put(ctx.db, &sect).await;
                }
                if o.hit {
                    let _ = news::add_news(ctx.db, unit.own, NewsVerb::LhitMine as u8, 0, 1).await;
                    out.push_str(&format!(
                        "1 Unit {} hit a mine, now {}%\n", unit.uid, unit.effic
                    ));
                    break;
                }
            }
        }

        if !path_taken.is_empty() {
            let from_xy = ctx.format_xy(unit.x, unit.y); // already updated
            let path_str: String = path_taken.iter().collect();
            out.push_str(&format!(
                "1 Unit {} marched {}: now at {}\n",
                unit.uid, path_str, from_xy,
            ));

            if let Err(e) = land_units::put(ctx.db, &unit).await {
                out.push_str(&format!("1 Unit {}: save error: {e}\n", unit.uid));
            } else {
                // Units and planes riding this one (a train) go along.
                out.push_str(&crate::subs::lndsub::carry_cargo_units(
                    ctx.db, None, Some(unit.uid), unit.x, unit.y,
                ).await);
            }
        }
    }

    if processed == 0 {
        out.push_str("1 No matching land units.\n");
    }
    out.push_str("0 march\n");
    out
}

/// Parse the route string into a sequence of direction indices (1–6).
/// If the route looks like "X,Y" coordinates, use cost-weighted pathfinding.
async fn build_route(
    route_str: &str,
    from_x: Coord,
    from_y: Coord,
    mobtype: MobType,
    ctx: &CmdCtx<'_>,
) -> Result<Vec<u8>, String> {
    // Check if the route is a destination coordinate
    if let Some((rx, ry)) = parse_rel_xy(route_str) {
        let dx = ctx.x_abs(rx);
        let dy = ctx.y_abs(ry);

        // Route by real movement cost rather than hop count, so a unit takes
        // the longer road over good ground instead of the shorter track over
        // mountains.  Sectors are snapshotted because the pathfinder is sync.
        let all_sects = sectors::get_all(ctx.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;

        use std::collections::HashMap;
        let cost_map: HashMap<(Coord, Coord), f64> = all_sects
            .iter()
            .filter_map(|s| {
                let c = s.mcost(mobtype);
                (c >= 0.0).then_some(((s.x, s.y), c))
            })
            .collect();

        let dirs = find_path_costed(
            from_x, from_y, dx, dy, ctx.world_x, ctx.world_y,
            |nx, ny| cost_map.get(&(nx, ny)).copied(),
        );

        if dirs.is_empty() && (from_x != dx || from_y != dy) {
            return Err(format!(
                "no passable path to {}",
                ctx.format_xy(dx, dy),
            ));
        }
        return Ok(dirs);
    }

    // Otherwise treat as direction chars
    let mut dirs = Vec::new();
    for ch in route_str.chars() {
        match dir_from_char(ch) {
            Some(d) if d >= DIR_FIRST && d <= DIR_LAST => dirs.push(d as u8),
            Some(0) => break, // DIR_STOP ('h')
            _ => return Err(format!("unknown direction character '{ch}'")),
        }
    }
    Ok(dirs)
}
