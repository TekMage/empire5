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
// Ported from: src/lib/commands/fly.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Ken Stevens, 1995

// "fly" command — move planes to a friendly sector, or aboard ships
// sitting there.
//
// Usage: fly PLANE-SPEC DEST-SECT [SHIP-SPEC]
//
// PLANE-SPEC: "*", a uid, a range ("0-5"), a list, "~" (no wing), or a
// wing letter.  DEST-SECT: destination (relative "X,Y").  SHIP-SPEC:
// the ships to land on, in uid order: a uid, list, range or fleet
// letter.  Without it, every ship of yours there that can take planes
// is tried.
//
// 4.4.1 asks "Carrier #?" and lands the flight on the ship you name
// (ref: pln_where_to_land()).  This server can't prompt mid-command,
// so the choice is the SHIP-SPEC argument instead.  Each plane goes to
// the first named ship with room for its kind (fixed-wing, chopper,
// extra-light; ref: carrier_planes(), ship_can_carry()), else lands in
// the sector if it may, else turns back to its base if it has the
// range for the trip home, else crashes.
//
// Sector landing, as 4.4.1: the sector must be yours; a plane needs
// VTOL to land anywhere but an airfield of 60% or more, and must also
// be a helicopter to land in mountains.

use empire_db::{planes, sectors, ships};
use empire_types::plane::Plane;
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use empire_types::sector::{Sector, SectorType};
use empire_types::ship_chr::ShipChr;

use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;
use crate::subs::geo::map_dist;
use crate::subs::aircombat::fly_route;
use crate::subs::plnsub::{pln_capable, pln_fly_cost, pln_fuel, pln_put_or_kill, pln_range, plane_spec_matches};
use rand::SeedableRng;
use rand::rngs::StdRng;
use crate::subs::shipcarry;
use crate::subs::shpsub::ship_spec_matches;

/// Airfield efficiency needed for planes without VTOL.  ref: pln_where_to_land()
const AIRFIELD_LAND_EFF: i8 = 60;

/// Plane flags needed to land in sector `s`, or None if no plane may.
/// ref: pln_where_to_land()
fn sector_landing_flags(s: &Sector, cnum: u8, is_deity: bool) -> Option<PlaneChrFlags> {
    if s.own != cnum && !is_deity {
        return None;
    }
    if s.sector_type == SectorType::Sea {
        return None;
    }
    let mut need = PlaneChrFlags::empty();
    if s.sector_type == SectorType::Mountain {
        need |= PlaneChrFlags::HELO;
    }
    if s.sector_type != SectorType::Airfield || s.effic < AIRFIELD_LAND_EFF {
        need |= PlaneChrFlags::VTOL;
    }
    Some(need)
}

/// Why a plane can't land in the sector, for the message.
fn landing_need_text(need: PlaneChrFlags) -> &'static str {
    if need.contains(PlaneChrFlags::HELO) {
        "only helicopters can land in mountains"
    } else {
        "only VTOL planes can land anywhere but an airfield of 60% or more"
    }
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: fly PLANE-SPEC DEST-SECT [SHIP-SPEC]\n".to_string();
    }

    let plane_spec = parts[0];
    let Some((rx, ry)) = parse_rel_xy(parts[1]) else {
        return format!("a Bad sector specification: '{}'\n", parts[1]);
    };
    let ship_spec = parts.get(2).copied();
    let dx = ctx.x_abs(rx);
    let dy = ctx.y_abs(ry);
    let dest_xy = ctx.format_xy(dx, dy);

    let dest = match sectors::get_at(ctx.db, dx, dy).await {
        Ok(Some(v)) => v,
        Ok(None) => return format!("a Sector {dest_xy} doesn't exist\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let ships_here = match ships::get_at_xy(ctx.db, dx, dy).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let ship_chrs = ShipChr::all();
    let carriers: Vec<_> = shipcarry::eligible_carriers(&ships_here, ship_chrs, ctx.cnum, ctx.is_deity, dx, dy)
        .into_iter()
        .filter(|s| ship_spec.is_none_or(|sp| ship_spec_matches(sp, s)))
        .collect();

    let sector_need = sector_landing_flags(&dest, ctx.cnum, ctx.is_deity);

    let mut out = String::new();
    if let Some(sp) = ship_spec {
        if carriers.is_empty() {
            out.push_str(&format!("1 No ship '{sp}' at {dest_xy} can take planes.\n"));
        }
    }
    if sector_need.is_none() && carriers.is_empty() && ship_spec.is_none() {
        return format!("a {dest_xy} is not yours, and none of your ships there can take planes.\n");
    }

    let all_planes = match planes::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let chrs = PlaneChr::all();
    let selected: Vec<_> = all_planes
        .into_iter()
        .filter(|p| p.own == ctx.cnum && plane_spec_matches(plane_spec, p))
        .collect();
    if selected.is_empty() {
        return "a No planes match that specification.\n".to_string();
    }

    out.push_str(&format!("1 Flying {} plane(s) to {dest_xy}\n", selected.len()));

    // Per-ship manifest, seeded from the DB and updated as planes land,
    // so capacity holds across the whole flight.
    let mut manifests: Vec<Vec<Plane>> = Vec::with_capacity(carriers.len());
    for c in &carriers {
        manifests.push(planes::get_on_ship(ctx.db, c.uid).await.unwrap_or_default());
    }

    let (mut landed, mut grounded, mut returned, mut crashed) = (0u32, 0u32, 0u32, 0u32);

    // Ready the flight: capable, in range, fuelled, charged for the trip.
    let mut flyers: Vec<Plane> = Vec::new();
    for mut plane in selected {
        let Some(chr) = chrs.get(plane.plane_type as usize) else {
            out.push_str(&format!("1 Plane #{}: unknown type - skipped\n", plane.uid));
            grounded += 1;
            continue;
        };
        if !pln_capable(&plane, chr) {
            out.push_str(&format!(
                "1 Plane #{}: not capable of flying (effic {}%, mob {})\n",
                plane.uid, plane.effic, plane.mobil,
            ));
            grounded += 1;
            continue;
        }
        let dist = map_dist(plane.x, plane.y, dx, dy, ctx.world_x, ctx.world_y);
        let max_range = pln_range(&plane, chr);
        if dist > max_range {
            out.push_str(&format!(
                "1 Plane #{}: out of range (dist {dist}, range {max_range})\n",
                plane.uid,
            ));
            grounded += 1;
            continue;
        }
        // Fuel from its base (ref: pln_equip)
        let mut one = vec![plane];
        let note = pln_fuel(ctx.db, &mut one, false).await;
        let Some(p) = one.pop() else {
            out.push_str(&note);
            grounded += 1;
            continue;
        };
        plane = p;
        pln_fly_cost(&mut plane, chr, dist, false);
        flyers.push(plane);
    }

    // Each base's planes fly the route together: flak and fighters over
    // hostile ground on the way.  ref: ac_encounter() in fly.c
    let mut bases: Vec<(i16, i16)> = flyers.iter().map(|p| (p.x, p.y)).collect();
    bases.sort_unstable();
    bases.dedup();
    let mut arrived: Vec<Plane> = Vec::new();
    let mut gone: Vec<Plane> = Vec::new();
    let mut rng = StdRng::from_entropy();
    for (bx, by) in bases {
        let mut group: Vec<Plane> = flyers.iter().filter(|p| (p.x, p.y) == (bx, by)).cloned().collect();
        out.push_str(&fly_route(ctx.db, &mut group, &mut gone, bx, by, dx, dy, ctx.cnum,
            ctx.world_x, ctx.world_y, &mut rng).await);
        arrived.extend(group);
    }
    for p in &gone {
        pln_put_or_kill(ctx.db, p).await;
    }
    let lost = gone.len() as u32;

    for mut plane in arrived {
        let chr = &chrs[plane.plane_type as usize];
        let dist = map_dist(plane.x, plane.y, dx, dy, ctx.world_x, ctx.world_y);
        let max_range = pln_range(&plane, chr);

        // 1. The named ships, in uid order.
        let ship_slot = carriers.iter().enumerate().find_map(|(i, c)| {
            let c_chr = ship_chrs.get(c.ship_type as usize)?;
            shipcarry::ship_can_carry(c_chr, &manifests[i], chrs, chr.flags).then_some(i)
        });
        if let Some(i) = ship_slot {
            let c = carriers[i];
            plane.ship = c.uid;
            plane.land = -1;
            plane.x = c.x;
            plane.y = c.y;
            match planes::put(ctx.db, &plane).await {
                Ok(()) => {
                    manifests[i].push(plane.clone());
                    out.push_str(&format!("1 Plane #{} landed aboard ship #{}\n", plane.uid, c.uid));
                    landed += 1;
                }
                Err(e) => out.push_str(&format!("1 Plane #{}: save error: {e}\n", plane.uid)),
            }
            continue;
        }

        // 2. The sector.
        let sector_why = match sector_need {
            Some(need) if chr.flags.contains(need) => None,
            Some(need) => Some(landing_need_text(need)),
            None => Some("the sector isn't yours"),
        };
        if sector_why.is_none() {
            plane.x = dx;
            plane.y = dy;
            plane.ship = -1;
            plane.land = -1;
            match planes::put(ctx.db, &plane).await {
                Ok(()) => landed += 1,
                Err(e) => out.push_str(&format!("1 Plane #{}: save error: {e}\n", plane.uid)),
            }
            continue;
        }
        let why = sector_why.unwrap_or_default();
        let cant_land = |why: &str| {
            if carriers.is_empty() {
                format!("can't land ({why})")
            } else {
                format!("no room aboard, and can't land in the sector ({why})")
            }
        };

        // 3. Home, if it has the range for the round trip.
        if dist * 2 <= max_range {
            pln_fly_cost(&mut plane, chr, dist, false);
            match planes::put(ctx.db, &plane).await {
                Ok(()) => {
                    out.push_str(&format!(
                        "1 Plane #{}: {} - returns to base at {}\n",
                        plane.uid, cant_land(why), ctx.format_xy(plane.x, plane.y),
                    ));
                    returned += 1;
                }
                Err(e) => out.push_str(&format!("1 Plane #{}: save error: {e}\n", plane.uid)),
            }
            continue;
        }

        // 4. Nowhere to go.
        plane.effic = 0;
        match planes::put(ctx.db, &plane).await {
            Ok(()) => {
                out.push_str(&format!(
                    "1 Plane #{}: {}, and not enough range to get home - crashes and burns\n",
                    plane.uid, cant_land(why),
                ));
                crashed += 1;
            }
            Err(e) => out.push_str(&format!("1 Plane #{}: save error: {e}\n", plane.uid)),
        }
    }

    if landed > 0 {
        out.push_str(&format!("1 {landed} plane(s) landed safely at {dest_xy}.\n"));
    }
    if returned > 0 {
        out.push_str(&format!("1 {returned} plane(s) turned back to base.\n"));
    }
    if grounded > 0 {
        out.push_str(&format!("1 {grounded} plane(s) could not fly.\n"));
    }
    if crashed > 0 {
        out.push_str(&format!("1 {crashed} plane(s) had nowhere to land and crashed.\n"));
    }
    if lost > 0 {
        out.push_str(&format!("1 {lost} plane(s) shot down or turned back on the way.\n"));
    }
    out.push_str("0 fly\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::commodity::Inventory;
    use empire_types::sector::DistEntry;

    fn sect(t: SectorType, own: u8, effic: i8) -> Sector {
        Sector { seqno: Default::default(),
            uid: 0, own, x: 0, y: 0, sector_type: t, effic, mobil: 0,
            off: false, loyal: 0, terr: [0; 4], dterr: 0, dist_x: 0, dist_y: 0,
            avail: 0, flags: 0, elev: 0, work: 100, coastal: false, new_type: t,
            min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0, old_own: own, che: 0,
            che_target: 0, road: 0, rail: 0, defense: 0, items: Inventory::zero(),
            del: [DistEntry::default(); 26], mines: 0, pstage: 0, ptime: 0, fallout: 0,
        }
    }

    #[test]
    fn landing_rules_match_4_4_1() {
        let v = PlaneChrFlags::VTOL;
        let k = PlaneChrFlags::HELO;
        assert_eq!(sector_landing_flags(&sect(SectorType::Airfield, 6, 100), 6, false), Some(PlaneChrFlags::empty()));
        assert_eq!(sector_landing_flags(&sect(SectorType::Airfield, 6, 59), 6, false), Some(v));
        assert_eq!(sector_landing_flags(&sect(SectorType::Harbor, 6, 100), 6, false), Some(v));
        assert_eq!(sector_landing_flags(&sect(SectorType::Mountain, 6, 100), 6, false), Some(v | k));
        assert_eq!(sector_landing_flags(&sect(SectorType::Airfield, 5, 100), 6, false), None);
        assert_eq!(sector_landing_flags(&sect(SectorType::Sea, 6, 0), 6, false), None);
    }
}
