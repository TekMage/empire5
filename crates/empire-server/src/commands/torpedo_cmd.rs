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
// Ported from: src/lib/commands/torp.c (c_torpedo)

// "torpedo" command — ships with torpedo capability attack an enemy ship.
//
// Usage: torpedo <ship-spec> <target-ship-uid>
//   torpedo 3 12        fire ship #3's torpedoes at ship #12
//   torp 0-2 12         ships 0-2 each take a shot at ship #12
//   torp c 12           every ship in fleet c takes a shot at ship #12
//
// <ship-spec> accepts a uid, a uid range, a comma list, "*", "~" (ships
// with no fleet assigned), or a single letter naming a fleet (see
// 'info fleetadd').
//
// Unlike deck guns (`fire`), torpedoes always cost 3 shells and mobility
// whether or not they hit — see info/torpedo for the full mechanics and
// documented v1 gaps (no line-of-sight check, no submerged/surfaced ship
// state).

use rand::SeedableRng;
use rand::rngs::StdRng;

use empire_db::ships::SHIP_MINEFF;
use empire_db::{news, ships, telegrams};
use empire_types::ship::Ship;
use empire_types::news::NewsVerb;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use empire_types::commodity::Item;
use super::ctx::CmdCtx;
use crate::subs::supply::shp_supply;
use crate::subs::geo::map_dist;
use crate::subs::shpsub::{
    ship_spec_matches, shp_can_torp, shp_damage, shp_dchrg, shp_fire, shp_fire_range,
    shp_torp_at_ship, shp_torp_range,
};
use crate::subs::tech::roundrange;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: torpedo <ship-uid-spec> <target-ship-uid>\n".to_string();
    }
    let firer_spec = parts[0];
    let Ok(target_uid) = parts[1].parse::<i32>() else {
        return format!("a Bad ship uid '{}'\n", parts[1]);
    };

    // Torpedo boats draw their three shells from the supply network.
    // ref: shp_torp() -> shp_supply(sp, I_SHELL, SHP_TORP_SHELLS)
    {
        let mut rng = StdRng::from_entropy();
        for mut s in ships::get_all(ctx.db).await.unwrap_or_default() {
            if (s.own == ctx.cnum || ctx.is_deity) && s.own != 0 && ship_spec_matches(firer_spec, &s)
                && ShipChr::for_type(s.ship_type as usize).is_some_and(|c| c.flags.contains(ShipChrFlags::TORP))
            {
                shp_supply(ctx, &mut s, Item::Shell, 3, &mut rng).await;
            }
        }
    }
    let mut all_ships = match ships::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };

    let firer_uids: Vec<i32> = all_ships.iter()
        .filter(|s| (s.own == ctx.cnum || ctx.is_deity) && ship_spec_matches(firer_spec, s))
        .map(|s| s.uid)
        .collect();
    if firer_uids.is_empty() {
        return "a No ships match that specification.\n".to_string();
    }
    if firer_uids.contains(&target_uid) {
        return "a A ship can't torpedo itself\n".to_string();
    }

    let Some(target) = all_ships.iter().find(|s| s.uid == target_uid).cloned() else {
        return format!("a No ship #{target_uid}\n");
    };
    let Some(def_mchr) = ShipChr::for_type(target.ship_type as usize) else {
        return "a Unknown target ship type\n".to_string();
    };

    let mut out = String::new();
    let mut rng = StdRng::from_entropy();
    let Some(tidx) = all_ships.iter().position(|s| s.uid == target_uid) else {
        return format!("a No ship #{target_uid}\n");
    };
    let vown = target.own;
    let ntorping = firer_uids.len();
    let mut tels: Vec<(u8, String)> = Vec::new();

    for firer_uid in firer_uids.iter().copied() {
        let Some(idx) = all_ships.iter().position(|s| s.uid == firer_uid) else { continue };
        let Some(att_mchr) = ShipChr::for_type(all_ships[idx].ship_type as usize) else {
            out.push_str(&format!("1 Ship #{firer_uid}: unknown type - skipped\n"));
            continue;
        };
        if all_ships[tidx].effic < SHIP_MINEFF {
            break; // already sunk
        }

        if !shp_can_torp(&all_ships[idx], att_mchr) {
            out.push_str(&format!(
                "1 Ship #{firer_uid}: not eligible to fire torpedoes (effic, TORP capability, ammo, or mobility)\n"
            ));
            continue;
        }
        if def_mchr.flags.contains(ShipChrFlags::SUBMARINE) && !att_mchr.flags.contains(ShipChrFlags::SUB_TORP) {
            out.push_str(&format!(
                "1 Ship #{firer_uid}: can't target a submarine (needs sub-torpedo capability)\n"
            ));
            continue;
        }

        let dist = map_dist(all_ships[idx].x, all_ships[idx].y, all_ships[tidx].x, all_ships[tidx].y,
            ctx.world_x, ctx.world_y);
        let range = shp_torp_range(&all_ships[idx], att_mchr);
        if dist > range {
            out.push_str(&format!("1 Ship #{firer_uid}: target out of torpedo range\n"));
            continue;
        }

        let is_sub = att_mchr.flags.contains(ShipChrFlags::SUBMARINE);
        // A surface torpedo boat has to make its attack run under the
        // defenders' guns; a submarine is only found after it fires.
        // ref: c_torpedo()
        if !is_sub {
            out.push_str("1 Starting our attack run...\n");
            anti_torp(&mut all_ships, idx, vown, ntorping, ctx, &mut rng, &mut out, &mut tels);
            if all_ships[idx].effic < SHIP_MINEFF {
                out.push_str(&format!("1 Ship #{firer_uid} sinks before it can fire!\n"));
                continue;
            }
        }

        let (attacker, victim) = two_mut(&mut all_ships, idx, tidx);
        let result = shp_torp_at_ship(attacker, att_mchr, victim, def_mchr, dist, &mut rng);

        if result.hit {
            out.push_str(&format!(
                "1 Ship #{firer_uid}: torpedo hits! {} damage to ship #{target_uid} (effic now {}%)\n",
                result.damage, all_ships[tidx].effic
            ));
            if vown != ctx.cnum && vown != 0 {
                // The victim's nation is the news actor.  A submarine stays
                // anonymous; a surface torpedo boat made its run in plain
                // sight, so it is named.  A sinking is reported without
                // naming the attacker either way.
                // ref: c_torpedo() nreport(vshipown, N_TORP_SHIP / N_SHIP_TORP, ...)
                let (verb, other) = if result.target_sunk {
                    (NewsVerb::TorpSunk, 0)
                } else if is_sub {
                    (NewsVerb::TorpShip, 0)
                } else {
                    (NewsVerb::ShipTorp, ctx.cnum)
                };
                let _ = news::add_news(ctx.db, vown, verb as u8, other, 1).await;
                tels.push((vown, format!("Ship #{target_uid} torpedoed for {} damage", result.damage)));
            }
            if result.target_sunk {
                out.push_str(&format!("1 Ship #{target_uid} sinks!\n"));
            }
        } else {
            out.push_str(&format!("1 Ship #{firer_uid}: torpedo misses.\n"));
            if vown != ctx.cnum && vown != 0 {
                tels.push((vown, format!("Torpedo sighted by ship #{target_uid}")));
            }
        }

        if is_sub {
            anti_torp(&mut all_ships, idx, vown, ntorping, ctx, &mut rng, &mut out, &mut tels);
        }
    }

    // Every ship of the victim's owner may have spent ammunition.
    for s in all_ships.iter().filter(|s| firer_uids.contains(&s.uid) || s.own == vown || s.uid == target_uid) {
        let _ = ships::put(ctx.db, s).await;
    }
    for (to, body) in tels {
        let _ = telegrams::send(ctx.db, to, 0, telegrams::TEL_NORM, &body).await;
    }

    if out.is_empty() {
        out.push_str("1 Nothing fired.\n");
    }
    out.push_str("0 torpedo\n");
    out
}

/// Two distinct elements of a slice, both mutable.
fn two_mut(v: &mut [Ship], a: usize, b: usize) -> (&mut Ship, &mut Ship) {
    assert_ne!(a, b);
    if a < b {
        let (lo, hi) = v.split_at_mut(b);
        (&mut lo[a], &mut hi[0])
    } else {
        let (lo, hi) = v.split_at_mut(a);
        (&mut hi[0], &mut lo[b])
    }
}

/// The victim's owner fights back: every one of its ships that can
/// reach the torpedo boat answers it, until it sinks.  A ship that can
/// torpedo it does (subs only by ships that can torpedo subs); one that
/// can't drops depth charges on a sub, or shells a surface boat (a sub's
/// deck gun can't).  With more than two boats attacking, each answer is
/// spread over them.  ref: anti_torp(), fire_torp(), fire_dchrg() in torp.c
#[allow(clippy::too_many_arguments)]
fn anti_torp(
    ships: &mut [Ship],
    f: usize,
    vown: u8,
    ntorping: usize,
    ctx: &CmdCtx<'_>,
    rng: &mut StdRng,
    out: &mut String,
    tels: &mut Vec<(u8, String)>,
) {
    if vown == 0 || ships[f].own == vown {
        return;
    }
    let Some(sub_chr) = ShipChr::for_type(ships[f].ship_type as usize) else { return };
    let target_is_sub = sub_chr.flags.contains(ShipChrFlags::SUBMARINE);
    let spread = |dam: i32| if ntorping > 2 { dam / (ntorping as i32 / 2) } else { dam };
    let what = |uid: i32| if target_is_sub { format!("sub #{uid}") } else { format!("ship #{uid}") };

    for d in 0..ships.len() {
        if ships[f].effic < SHIP_MINEFF {
            break;
        }
        if d == f || ships[d].own != vown || ships[d].effic < SHIP_MINEFF {
            continue;
        }
        let Some(dd_chr) = ShipChr::for_type(ships[d].ship_type as usize) else { continue };
        let range = map_dist(ships[d].x, ships[d].y, ships[f].x, ships[f].y, ctx.world_x, ctx.world_y);
        let (dd_uid, sub_uid) = (ships[d].uid, ships[f].uid);

        // fire_torp()
        if (!target_is_sub || dd_chr.flags.contains(ShipChrFlags::SUB_TORP))
            && shp_can_torp(&ships[d], dd_chr)
            && range <= shp_torp_range(&ships[d], dd_chr)
        {
            out.push_str("1 Captain! Torpedoes sighted!\n");
            let (dd, sub) = two_mut(ships, d, f);
            let before = sub.effic;
            // shp_torp_at_ship applies the full roll; undo and spread it
            // when several boats share the answer.
            let probe = sub.clone();
            let r = shp_torp_at_ship(dd, dd_chr, sub, sub_chr, range, rng);
            if r.hit {
                *sub = probe;
                shp_damage(sub, spread(r.damage), sub_chr.armor);
                out.push_str(&format!("1 BOOM!... {} now {}%\n", what(sub_uid), sub.effic));
                tels.push((vown, format!("Ship #{dd_uid} torpedoed {} (it was {}%, now {}%)",
                    what(sub_uid), before, sub.effic)));
            } else {
                out.push_str("1 Missed!\n");
                tels.push((vown, format!("Ship #{dd_uid} missed {} with a torpedo", what(sub_uid))));
            }
            continue;
        }

        // fire_dchrg()
        if range > roundrange(shp_fire_range(&ships[d], dd_chr), rng) {
            continue;
        }
        let dam = if !target_is_sub {
            if dd_chr.flags.contains(ShipChrFlags::SUBMARINE) {
                continue; // a sub's deck gun can't return fire
            }
            let Some(dam) = shp_fire(&mut ships[d], dd_chr, rng) else { continue };
            out.push_str(&format!("1 Kaboom!!! Incoming shells!\n1 BLAM! {} damage!\n", spread(dam)));
            tels.push((vown, format!("Ship #{dd_uid} fired at ship #{sub_uid}")));
            dam
        } else {
            let Some(dam) = shp_dchrg(&mut ships[d], dd_chr, rng) else { continue };
            out.push_str(&format!(
                "1 CAPTAIN!  !!Depth charges!!...\n1 click...WHAM!  {} damage!\n", spread(dam)));
            tels.push((vown, format!("Ship #{dd_uid} depth charged sub #{sub_uid}")));
            dam
        };
        shp_damage(&mut ships[f], spread(dam), sub_chr.armor);
        if ships[f].effic < SHIP_MINEFF {
            out.push_str(&format!("1 {} sinks!\n", what(sub_uid)));
        }
    }
}

#[cfg(test)]
mod sinking_tests {
    use crate::commands::test_world::{TestWorld, BLUE, RED};
    use empire_db::{planes, relations::Relation};
    use empire_types::commodity::Item;

    /// Planes and units used to outlive the ship under them.
    #[tokio::test]
    async fn a_carrier_takes_its_planes_down() {
        let w = TestWorld::new("torp-cargo").await;
        w.relate(RED, BLUE, Relation::AtWar).await;
        w.ship(2, BLUE, 22, 4, "car", |s| s.effic = 25).await;
        w.plane(5, BLUE, 22, 4, "f1", |p| p.ship = 2).await;
        w.land(5, BLUE, 22, 4, "inf", |u| u.ship = 2).await;
        for _ in 0..60 {
            w.ship(1, RED, 20, 4, "sb", |s| {
                s.items.set(Item::Shell, 30);
                s.items.set(Item::Gun, 5);
            }).await;
            let out = w.cmd(RED, "torpedo 1 2").await;
            if w.vessel(2).await.own != 0 {
                assert!(planes::get(w.db(), 5).await.unwrap().is_some(), "{out}");
                continue;
            }
            assert!(planes::get(w.db(), 5).await.unwrap().is_none());
            assert_eq!(w.unit(5).await.own, 0);
            assert!(w.mail(BLUE).await.contains("Lost with ship #2: "));
            return;
        }
        panic!("never sank");
    }
}
