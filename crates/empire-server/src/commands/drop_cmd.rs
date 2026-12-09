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
// Ported from: src/lib/commands/drop.c, src/lib/commands/para.c and
// pln_equip()/pln_dropoff()/pln_mine() in src/lib/subs/plnsub.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Ken Stevens, 1995
//    Steve McClure, 1998-2000
//    Markus Armbruster, 2004-2021

// "drop" and "paradrop": cargo planes fly goods to a friendly sector or
// sea mines into a sea sector; paratroopers air-assault an enemy one.
//
//   drop     <planes> <escorts> <ap-sect> <path|dest> <item>
//   paradrop <planes> <escorts> <ap-sect> <path|dest>
//
// The planes take their load from their base, fly the route (flak at
// every sector, interceptors at the target, both skipped if the flight
// evades), drop it, and fly home.

use std::collections::HashMap;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use empire_db::relations::Relation;
use empire_db::{land_units, nations, news, planes, relations, sectors, ships, telegrams};
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::news::NewsVerb;
use empire_types::plane::{Plane, PLANE_MIN_EFF};
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use empire_types::sector::SectorType;

use super::ctx::CmdCtx;
use super::load_cmd::parse_item_name;
use super::sector_sel::parse_rel_xy;
use crate::subs::aircombat::{air_combat, find_interceptors, flak_over, flight_evades, sam_intercept};
use crate::subs::attsub::at_war;
use crate::subs::supply::supplied_defenders;
use crate::subs::combat::{
    calcodds, dtotal_supported, fight, mine_dsupport, ototal, round_by, sector_strength, takemob, FightEnv, Fighter, Mode,
    Side, Troops,
};
use crate::subs::damage::{damage, eff_damage};
use crate::subs::geo::{neighbors, x_norm, y_norm, DIROFF};
use crate::subs::plnsub::{
    pln_capable, pln_fly_cost, pln_fuel, pln_load, pln_put_or_kill, pln_range, plane_spec_matches,
};
use crate::subs::revolt::hap_fact;
use crate::subs::shpsub::MINES_MAX;
use crate::subs::takeover::takeover_sector;

const ITEM_MAX: i32 = 9999;

/// Pounds per unit of each item.  ref: i_lbs in item.config
fn item_lbs(i: Item) -> i32 {
    match i {
        Item::Gun => 10,
        Item::Dust => 5,
        Item::Bar => 50,
        Item::Uw => 2,
        Item::Rad => 8,
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mission {
    /// Cargo to a friendly sector.
    Drop,
    /// Sea mines.
    Mine,
    /// Paratroopers.
    Para,
}

pub async fn run_drop(args: &str, ctx: &CmdCtx<'_>) -> String {
    run(args, ctx, false).await
}

pub async fn run_paradrop(args: &str, ctx: &CmdCtx<'_>) -> String {
    run(args, ctx, true).await
}

async fn run(args: &str, ctx: &CmdCtx<'_>, para: bool) -> String {
    let name = if para { "paradrop" } else { "drop" };
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 4 || (!para && parts.len() < 5) {
        return if para {
            "a Usage: paradrop <planes> <escorts> <ap-sect> <path|dest>\n".into()
        } else {
            "a Usage: drop <planes> <escorts> <ap-sect> <path|dest> <item>\n".into()
        };
    }
    let Some((rx, ry)) = parse_rel_xy(parts[2]) else {
        return format!("a Bad assembly point '{}'\n", parts[2]);
    };
    let (ax, ay) = (ctx.x_abs(rx), ctx.y_abs(ry));
    let path = match super::recon_cmd::build_flight_path(parts[3], ax, ay, ctx) {
        Ok(p) => p,
        Err(e) => return format!("a {e}\n"),
    };
    let (mut tx, mut ty) = (ax, ay);
    for &d in &path {
        let (dx, dy) = DIROFF[d as usize];
        tx = x_norm(tx + dx, ctx.world_x);
        ty = y_norm(ty + dy, ctx.world_y);
    }
    let mut out = format!(
        "1 {} is {}\n1 range to target is {}\n",
        if para { "LZ" } else { "target" },
        ctx.format_xy(tx, ty),
        path.len()
    );
    let target = match sectors::get_at(ctx.db, tx, ty).await {
        Ok(Some(s)) => s,
        _ => return format!("a Sector {} doesn't exist\n", ctx.format_xy(tx, ty)),
    };

    // ── What kind of mission ──
    let item;
    let mission;
    if para {
        if target.own == ctx.cnum {
            return "a You can't air-assault your own sector!\n".into();
        }
        if matches!(
            target.sector_type,
            SectorType::Mountain | SectorType::Sea | SectorType::Capital
                | SectorType::Fortress | SectorType::Wasteland
        ) {
            return format!("a You can't air-assault a {} sector!\n", empire_types::sector_chr::SectorChr::for_type(target.sector_type).name);
        }
        if target.own != 0 && !ctx.is_deity {
            let rel = relations::get(ctx.db, ctx.cnum, target.own).await.unwrap_or(Relation::Neutral);
            if !at_war(ctx.nat.status, rel) {
                return "a You are not at war with them. Declare war first.\n".into();
            }
        }
        item = Item::Milit;
        mission = Mission::Para;
    } else {
        let Some(it) = parse_item_name(parts[4]) else {
            return format!("a Drop off what? '{}' isn't an item\n", parts[4]);
        };
        item = it;
        let allied = target.own == ctx.cnum
            || (target.own != 0
                && relations::get(ctx.db, target.own, ctx.cnum).await.unwrap_or(Relation::Neutral)
                    == Relation::Allied);
        if allied {
            if item == Item::Civil {
                if target.own != ctx.cnum {
                    return "a Your civilians refuse to board a flight abroad!\n".into();
                }
                if target.own != target.old_own {
                    return "a Can't drop civilians into occupied sectors.\n".into();
                }
            }
            mission = Mission::Drop;
        } else {
            if item != Item::Shell {
                return format!("a You don't own {}!\n", ctx.format_xy(tx, ty));
            }
            mission = Mission::Mine;
        }
    }
    let want = match mission {
        Mission::Drop => PlaneChrFlags::CARGO,
        Mission::Mine => PlaneChrFlags::MINE,
        Mission::Para => PlaneChrFlags::PARA,
    };

    // ── Pick the planes (round trip range) ──
    let all = match planes::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let chrs = PlaneChr::all();
    let rng_need = 2 * path.len() as i32;
    let is_none = |s: &str| s == "none" || s == "~" || s.is_empty();
    let pick = |spec: &str, ok: &dyn Fn(&PlaneChr) -> bool, out: &mut String| -> Vec<Plane> {
        if is_none(spec) {
            return Vec::new();
        }
        all.iter()
            .filter(|p| p.own == ctx.cnum && p.x == ax && p.y == ay && plane_spec_matches(spec, p))
            .filter(|p| {
                let Some(c) = chrs.get(p.plane_type as usize) else { return false };
                if !pln_capable(p, c) || !ok(c) || c.flags.contains(PlaneChrFlags::MISSILE) {
                    return false;
                }
                let have = pln_range(p, c);
                if have < rng_need {
                    out.push_str(&format!("1 Plane #{} out of range ({have}:{rng_need})\n", p.uid));
                    return false;
                }
                true
            })
            .cloned()
            .collect()
    };
    let mut flight = pick(parts[0], &|c| c.flags.contains(want), &mut out);
    let mut escorts = pick(
        parts[1],
        &|c| c.flags.intersects(PlaneChrFlags::FIGHTER | PlaneChrFlags::ESCORT),
        &mut out,
    );
    if flight.is_empty() {
        out.push_str(&format!("a No {} planes at {} can fly that mission.\n",
            match mission { Mission::Drop => "cargo", Mission::Mine => "mine-laying", Mission::Para => "paratroop" },
            ctx.format_xy(ax, ay)));
        return out;
    }

    // ── Fuel, then load from the base ──
    out.push_str(&pln_fuel(ctx.db, &mut flight, false).await);
    out.push_str(&pln_fuel(ctx.db, &mut escorts, false).await);
    let mut loads: HashMap<i32, i32> = HashMap::new();
    let mut loaded = Vec::new();
    for p in flight {
        let c = &chrs[p.plane_type as usize];
        let mut load = pln_load(&p, c);
        if mission == Mission::Mine || c.flags.contains(PlaneChrFlags::VTOL) {
            load *= 2;
        }
        let needed = load / item_lbs(item);
        if needed <= 0 {
            out.push_str(&format!("1 Plane #{} can't contribute to mission\n", p.uid));
            continue;
        }
        match take_from_base(ctx, &p, item, needed).await {
            Ok(()) => {
                out.push_str(&format!("1 {} #{} equipped with {needed} {}\n", c.name, p.uid, item.name()));
                loads.insert(p.uid, needed);
                loaded.push(p);
            }
            Err(e) => out.push_str(&format!("1 {e}\n")),
        }
    }
    let mut flight = loaded;
    if flight.is_empty() {
        out.push_str(&format!("1 No planes could be equipped for the mission.\n0 {name}\n"));
        return out;
    }

    // ── The flight: flak along the way, fighters at the target ──
    let mut rng = StdRng::from_entropy();
    let mut gone: Vec<Plane> = Vec::new();
    let (mut cx, mut cy) = (ax, ay);
    for &d in &path {
        let (dx, dy) = DIROFF[d as usize];
        cx = x_norm(cx + dx, ctx.world_x);
        cy = y_norm(cy + dy, ctx.world_y);
        if !flight_evades(flight.iter().chain(&escorts), &mut rng) {
            out.push_str(&flak_over(ctx.db, &mut flight, &mut gone, cx, cy, ctx.cnum, &mut rng).await);
            out.push_str(&flak_over(ctx.db, &mut escorts, &mut gone, cx, cy, ctx.cnum, &mut rng).await);
        }
        if flight.is_empty() {
            break;
        }
    }
    if !flight.is_empty() && !flight_evades(flight.iter().chain(&escorts), &mut rng) {
        out.push_str(&sam_intercept(ctx.db, &mut flight, &mut gone, tx, ty, ctx.cnum,
            ctx.world_x, ctx.world_y, &mut rng).await);
        out.push_str(&sam_intercept(ctx.db, &mut escorts, &mut gone, tx, ty, ctx.cnum,
            ctx.world_x, ctx.world_y, &mut rng).await);
        let mut interceptors = find_interceptors(ctx.db, tx, ty, ctx.cnum, ctx.world_x, ctx.world_y)
            .await
            .unwrap_or_default();
        if !interceptors.is_empty() {
            out.push_str(&format!("1 Air combat: {} interceptor(s) scramble\n", interceptors.len()));
            let before: Vec<Plane> = flight.iter().chain(&escorts).cloned().collect();
            let mut both: Vec<Plane> = flight.drain(..).chain(escorts.drain(..)).collect();
            for line in air_combat(&mut both, &mut interceptors, chrs, chrs, &mut rng) {
                out.push_str(&format!("1 {line}\n"));
            }
            for p in &interceptors {
                pln_put_or_kill(ctx.db, p).await;
            }
            // Planes air_combat removed were destroyed.
            for p in before {
                if !both.iter().any(|q| q.uid == p.uid) {
                    let mut dead = p;
                    dead.effic = 0;
                    gone.push(dead);
                }
            }
            for p in both {
                if p.effic < PLANE_MIN_EFF {
                    gone.push(p);
                } else if loads.contains_key(&p.uid) {
                    flight.push(p);
                } else {
                    escorts.push(p);
                }
            }
        }
    }

    // ── Over the target ──
    let amt: i32 = flight.iter().map(|p| loads.get(&p.uid).copied().unwrap_or(0)).sum();
    if flight.is_empty() {
        out.push_str("1 No planes got through fighter defenses\n");
    } else {
        match mission {
            Mission::Drop => dropoff(ctx, item, amt, tx, ty, &mut out).await,
            Mission::Mine => mine(ctx, amt, tx, ty, &mut out).await,
            Mission::Para => paradrop(ctx, amt, tx, ty, &mut rng, &mut out).await,
        }
    }

    // ── Home again: everyone pays for the trip ──
    for p in flight.into_iter().chain(escorts).chain(gone) {
        let mut p = p;
        if p.effic >= PLANE_MIN_EFF {
            let c = &chrs[p.plane_type as usize];
            pln_fly_cost(&mut p, c, path.len() as i32, false);
        }
        pln_put_or_kill(ctx.db, &p).await;
    }
    out.push_str(&format!("0 {name}\n"));
    out
}

/// Take `n` of `item` from the plane's base (carrier, unit or sector).
/// ref: pln_equip()
async fn take_from_base(ctx: &CmdCtx<'_>, p: &Plane, item: Item, n: i32) -> Result<(), String> {
    let short = || format!("Not enough {} for plane #{}", item.name(), p.uid);
    if p.ship >= 0 {
        let Ok(Some(mut s)) = ships::get(ctx.db, p.ship).await else { return Err(short()) };
        if (s.items.get(item) as i32) < n {
            return Err(short());
        }
        s.items.add(item, -(n as i16));
        let _ = ships::put(ctx.db, &s).await;
    } else if p.land >= 0 {
        let Ok(Some(mut u)) = land_units::get(ctx.db, p.land).await else { return Err(short()) };
        if (u.items.get(item) as i32) < n {
            return Err(short());
        }
        u.items.add(item, -(n as i16));
        let _ = land_units::put(ctx.db, &u).await;
    } else {
        let Ok(Some(mut s)) = sectors::get_at(ctx.db, p.x, p.y).await else { return Err(short()) };
        if item == Item::Civil && s.old_own != p.own {
            return Err("You don't control those civilians!".into());
        }
        // Don't strip the last soldier or civilian from the airfield.
        let keep = i32::from(matches!(item, Item::Milit | Item::Civil)
            && s.items.get(Item::Milit) as i32 + s.items.get(Item::Civil) as i32 <= n);
        if (s.items.get(item) as i32) < n + keep {
            return Err(short());
        }
        s.items.add(item, -(n as i16));
        let _ = sectors::put(ctx.db, &s).await;
    }
    Ok(())
}

/// Land the cargo in a friendly sector.  ref: pln_dropoff()
async fn dropoff(ctx: &CmdCtx<'_>, item: Item, amt: i32, tx: Coord, ty: Coord, out: &mut String) {
    let Ok(Some(mut sect)) = sectors::get_at(ctx.db, tx, ty).await else { return };
    if sect.own == 0 {
        if sect.sector_type == SectorType::Sea {
            out.push_str(&format!("1 Your {} sink like a rock!\n", item.name()));
        } else {
            out.push_str(&format!("1 Your {} vanish without a trace.\n", item.name()));
        }
        return;
    }
    let allied = sect.own == ctx.cnum
        || relations::get(ctx.db, sect.own, ctx.cnum).await.unwrap_or(Relation::Neutral) == Relation::Allied;
    if !allied {
        out.push_str(&format!("1 You don't own {}!  Cargo jettisoned...\n", ctx.format_xy(tx, ty)));
        return;
    }
    if item == Item::Civil && sect.own != sect.old_own {
        out.push_str(&format!(
            "1 {} is occupied.  Your civilians suffer from identity crisis and die.\n",
            ctx.format_xy(tx, ty)
        ));
        return;
    }
    let mut amt = amt;
    let max = sect.item_max() as i32;
    let mut there = sect.items.get(item) as i32 + amt;
    if there > max {
        out.push_str(&format!("1 {} excess {} discarded\n", there - max, item.name()));
        amt -= there - max;
        there = max;
    }
    sect.items.set(item, there as i16);
    out.push_str(&format!("1 {amt} {} landed safely at {}\n", item.name(), ctx.format_xy(tx, ty)));
    if sect.own != ctx.cnum {
        let body = format!("{} planes drop {amt} {} in {},{}\n", ctx.nat.name, item.name(), tx, ty);
        let _ = telegrams::send(ctx.db, sect.own, 0, telegrams::TEL_NORM, &body).await;
    }
    let _ = sectors::put(ctx.db, &sect).await;
}

/// Sow sea mines from the air.  ref: pln_mine()
async fn mine(ctx: &CmdCtx<'_>, amt: i32, tx: Coord, ty: Coord, out: &mut String) {
    if amt <= 0 {
        return;
    }
    let Ok(Some(mut sect)) = sectors::get_at(ctx.db, tx, ty).await else { return };
    if sect.sector_type != SectorType::Sea {
        out.push_str("1 Your sea mines have no effect here.\n");
        return;
    }
    sect.mines = (sect.mines as i32 + amt).min(MINES_MAX) as i16;
    out.push_str(&format!("1 {amt} mines laid in {}.\n", ctx.format_xy(tx, ty)));
    let _ = sectors::put(ctx.db, &sect).await;
}

/// Air-assault: the dropped troops fight the sector's defenders, with no
/// support of their own.  ref: paradrop() in para.c
async fn paradrop(ctx: &CmdCtx<'_>, troops: i32, tx: Coord, ty: Coord, rng: &mut StdRng, out: &mut String) {
    let Ok(Some(mut target)) = sectors::get_at(ctx.db, tx, ty).await else { return };
    let def_own = target.own;
    if def_own == ctx.cnum {
        // Taken while we were in the air: just reinforce.
        target.items.add(Item::Milit, troops as i16);
        out.push_str(&format!("1 {troops} troops reinforce {}\n", ctx.format_xy(tx, ty)));
        let _ = sectors::put(ctx.db, &target).await;
        return;
    }
    let def_nat = if def_own != 0 { nations::get(ctx.db, def_own as i32).await.ok().flatten() } else { None };
    let def_name = def_nat.as_ref().map(|n| n.name.clone()).unwrap_or_else(|| "unowned".into());
    let def_mil = target.items.get(Item::Milit) as i32;
    out.push_str(&format!(
        "1 {} is a {}% {} {} with approximately {} military.\n",
        ctx.format_xy(tx, ty), round_by(target.effic as i32, 10), def_name,
        empire_types::sector_chr::SectorChr::for_type(target.sector_type).name, round_by(def_mil, 10)
    ));

    let all_units = land_units::get_all(ctx.db).await.unwrap_or_default();
    let mut off = Side { sources: vec![Troops { troops, eff: 1.0 }], units: Vec::new() };
    let dlist: Vec<Fighter> = supplied_defenders(ctx, all_units.iter()
        .filter(|u| def_own != 0 && u.own == def_own && u.x == tx && u.y == ty
            && u.ship < 0 && u.carried_by_land < 0), rng).await;
    let mut def = Side {
        sources: vec![Troops { troops: def_mil, eff: sector_strength(&target) }],
        units: dlist,
    };
    let mut retreat_sects = Vec::new();
    for (nx, ny) in neighbors(tx, ty, ctx.world_x, ctx.world_y) {
        if let Ok(Some(s)) = sectors::get_at(ctx.db, nx, ny).await {
            retreat_sects.push(s);
        }
    }
    let def_xy = |x: Coord, y: Coord| match def_nat.as_ref() {
        Some(n) => crate::subs::geo::format_xy(n, x, y, ctx.world_x, ctx.world_y),
        None => format!("{x},{y}"),
    };
    let mines = mine_dsupport(&target, ctx.cnum, false);
    if mines > 0.0 {
        out.push_str(&format!("1 Defending mines add {mines:.2}\n"));
    }
    let env = FightEnv {
        mode: Mode::Attack,
        land_mob_max: ctx.config.rates.land_mob_max,
        retreat_sects: &retreat_sects,
        def_xy: &def_xy,
        dsupport: 1.0 + mines,
    };
    let a_troops = off.troops();
    let d_bodies = def.bodies();
    let (o, d) = (ototal(Mode::Attack, &off), dtotal_supported(&def, &env));
    out.push_str(&format!("1           Final air-assault strength: {o:>8}\n"));
    out.push_str(&format!("1               Final defense strength: {d:>8}\n"));
    out.push_str(&format!("1                           Final odds: {:>8}%\n", (calcodds(o, d) * 100.0) as i32));

    let res = fight(&mut off, &mut def, &env, rng);
    for line in res.tally.lines() {
        out.push_str(&format!("1 {line}\n"));
    }
    let mut def_tel = String::new();
    for m in res.att_msgs.iter().chain(&res.def_msgs) {
        out.push_str(&format!("1 {m}\n"));
    }
    for m in &res.def_msgs {
        def_tel.push_str(m);
        def_tel.push('\n');
    }

    // Defender aftermath, as for an assault.
    if res.success {
        target.items.set(Item::Milit, 0);
    } else {
        target.items.set(Item::Milit, def.troops().max(0) as i16);
        if def_mil > 0 && res.d_cas > 0 && target.mobil >= 0 {
            let mob = target.mobil as i32;
            let newmob = damage(mob, 100 * res.d_cas.min(def_mil) / def_mil);
            target.mobil = (mob - (mob - newmob).min(20)) as i8;
        }
    }
    if d_bodies > 0 && res.d_cas > 0 {
        takemob(&mut def.units, res.d_cas as f64 / d_bodies as f64);
    }
    target.effic = eff_damage(target.effic as i32, (res.d_cas + res.a_cas) / 10) as i8;
    for f in &def.units {
        let _ = land_units::put(ctx.db, &f.unit).await;
    }
    out.push_str(&format!("1 - Casualties -\n1      Yours: {}\n1     Theirs: {}\n", res.a_cas, res.d_cas));

    let (verb, action) = if res.success {
        if def_own != 0 { (NewsVerb::PwonSect, "air-assaulting and taking") }
        else { (NewsVerb::ParaUnocc, "air-assaulting and taking") }
    } else {
        (NewsVerb::PloseSct, "trying to air-assault")
    };
    let _ = news::add_news(ctx.db, ctx.cnum, verb as u8, def_own, 1).await;
    if def_own != 0 {
        let body = format!(
            "{} lost {} troops {} {}\nWe lost {} troops defending\n{}",
            ctx.nat.name, res.a_cas, action, def_xy(tx, ty), res.d_cas, def_tel
        );
        let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
    }
    if !res.success {
        out.push_str("1 All of your troops were destroyed\n");
        let _ = sectors::put(ctx.db, &target).await;
        return;
    }

    // Survivors take the sector.  ref: take_def()
    let left = off.troops().min(a_troops).max(0);
    out.push_str(&format!("1 We have captured {}, sir!\n", ctx.format_xy(tx, ty)));
    let hap = def_nat.as_ref().map(|n| n.happiness).unwrap_or(0.0);
    takeover_sector(&mut target, ctx.cnum, hap_fact(ctx.nat.happiness, hap), rng.gen_range(0..100));
    target.items.set(Item::Milit, left as i16);
    let _ = sectors::put(ctx.db, &target).await;
    super::assault_cmd::take_contents(ctx, tx, ty, def_own, rng).await;
    out.push_str(&format!("1 {left} of your troops now occupy {}\n", ctx.format_xy(tx, ty)));
}
