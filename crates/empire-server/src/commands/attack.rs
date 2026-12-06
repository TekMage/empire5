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
// Ported from: src/lib/commands/atta.c and the A_ATTACK paths of
// src/lib/subs/attsub.c
// Known contributors to the original:
//    Ken Stevens, 1995
//    Steve McClure, 1996-2000

// "attack" command: storm an adjacent sector with military from your
// neighbouring sectors and land units standing next to it.
//
// Usage: attack SECT [MIL] [UNITS] [MOVE]
//
// MIL   — military from your adjacent sectors: a number, taken from the
//         sectors with the most to spare first, or "*" for all they can
//         send (default).  Each sector keeps one, and can only send as
//         many as its mobility pays for.
// UNITS — land units next to SECT to attack with (land-unit spec;
//         default: none).
// MOVE  — after a win, how many surviving military follow into the
//         sector: a number, "*" for all that can (default), or "none".
//         Attacking units move in unless MOVE is "none".
//
// 4.4.1 prompts for each sector's mil, each unit and the move-in; this
// server takes them on the command line instead.  Not ported: support
// fire, defensive reacting units, plague, capital capture.

use empire_db::{land_units, nations, news, relations, sectors, telegrams};
use empire_db::relations::Relation;
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land::{LandUnit, LAND_MIN_EFF};
use empire_types::land_chr::LandChrFlags;
use empire_types::news::NewsVerb;
use empire_types::sector::{MobType, Sector};
use empire_types::sector_chr::SectorChr;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::assault_cmd::take_contents;
use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;
use crate::subs::attsub::at_war;
use crate::subs::combat::{
    att_mobcost, attack_eff, attack_val, calcodds, dtotal_supported, fight, lchr, mine_dsupport, ototal, prland,
    round_by, sector_strength, takemob, FightEnv, Fighter, Mode, Side, Troops,
};
use crate::subs::damage::{damage, eff_damage};
use crate::subs::geo::neighbors;
use crate::subs::lndsub::{land_spec_matches, lnd_mobtype, lnd_pathcost};
use crate::subs::revolt::hap_fact;
use crate::subs::supply::{lnd_supply_all, supplied_defenders};
use crate::subs::takeover::takeover_sector;

/// "*" or a count.
#[derive(Clone, Copy)]
enum Amount {
    All,
    Some(i32),
}

fn parse_amount(s: Option<&&str>, default: Amount) -> Result<Amount, String> {
    match s {
        None => Ok(default),
        Some(&"*") => Ok(Amount::All),
        Some(&"none") => Ok(Amount::Some(0)),
        Some(t) => t.parse::<i32>().ok().filter(|n| *n >= 0).map(Amount::Some)
            .ok_or_else(|| format!("Bad number: {t}")),
    }
}

/// Spread a request over sources with `max[i]` available, biggest first.
fn spread(want: Amount, max: &[i32]) -> Vec<i32> {
    let mut take = vec![0; max.len()];
    let mut left = match want {
        Amount::All => i32::MAX,
        Amount::Some(n) => n,
    };
    let mut order: Vec<usize> = (0..max.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(max[i]));
    for i in order {
        let n = max[i].min(left).max(0);
        take[i] = n;
        left -= n;
    }
    take
}

/// An adjacent sector the attack comes from.
struct Source {
    sect: Sector,
    /// Mil it commits.
    troops: i32,
    /// Mobility the attack charges it.  ref: calc_mobcost()
    mobcost: i32,
}

/// Mobility a unit pays to follow into the conquered sector.
/// ref: take_move_in_mob() for A_ATTACK
fn move_in_mob(u: &mut LandUnit, target: &Sector, attacker: u8) {
    if let Some(c) = lchr(u) {
        let cost = lnd_pathcost(u, c, att_mobcost(target, attacker, lnd_mobtype(c)));
        u.mobil = (u.mobil as f64 - cost).max(-127.0) as i8;
    }
    u.harden = 0;
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return "a Usage: attack SECT [MIL] [UNITS] [MOVE]\n".to_string();
    }
    let Some((rx, ry)) = parse_rel_xy(parts[0]) else {
        return format!("a Bad sector: {}\n", parts[0]);
    };
    let tx = ctx.x_abs(rx);
    let ty = ctx.y_abs(ry);
    let mil_req = match parse_amount(parts.get(1), Amount::All) {
        Ok(a) => a,
        Err(e) => return format!("a {e}\n"),
    };
    let unit_spec = parts.get(2).copied().unwrap_or("none");
    let move_req = match parse_amount(parts.get(3), Amount::All) {
        Ok(a) => a,
        Err(e) => return format!("a {e}\n"),
    };
    let me = ctx.cnum;
    let here = |x: Coord, y: Coord| ctx.format_xy(x, y);
    let mut out = String::new();

    // ── Target ──
    let mut target = match sectors::get_at(ctx.db, tx, ty).await {
        Ok(Some(s)) => s,
        Ok(None) => return format!("a Sector {rx},{ry} doesn't exist\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let dchr = SectorChr::for_type(target.sector_type);
    if target.own == me {
        return "a You can't attack your own sector.\n".to_string();
    }
    if dchr.mob0 < 0.0 {
        return format!("a You can't attack a {} sector!\n", dchr.name);
    }
    let def_own = target.own;
    if def_own != 0 && !ctx.is_deity {
        let rel = relations::get(ctx.db, me, def_own).await.unwrap_or(Relation::Neutral);
        if !at_war(ctx.nat.status, rel) {
            let name = match nations::get(ctx.db, def_own as i32).await {
                Ok(Some(n)) => n.name,
                _ => format!("country #{def_own}"),
            };
            return format!("a You are not at war with {name}. Declare war first.\n");
        }
    }
    let def_nat = if def_own != 0 {
        nations::get(ctx.db, def_own as i32).await.ok().flatten()
    } else {
        None
    };

    // ── Neighbours: ours give mil and units, an ally's only units ──
    let mut adjacent: Vec<Sector> = Vec::new();
    let mut ally_or_own: Vec<bool> = Vec::new();
    for (nx, ny) in neighbors(tx, ty, ctx.world_x, ctx.world_y) {
        if let Ok(Some(s)) = sectors::get_at(ctx.db, nx, ny).await {
            let ok = if s.own == me {
                true
            } else if s.own != 0 {
                relations::get(ctx.db, s.own, me).await.ok() == Some(Relation::Allied)
            } else {
                false
            };
            ally_or_own.push(ok);
            adjacent.push(s);
        }
    }
    let all_units = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let near = |u: &LandUnit| {
        u.own == me && u.ship < 0 && u.carried_by_land < 0
            && adjacent.iter().zip(&ally_or_own).any(|(s, ok)| *ok && s.x == u.x && s.y == u.y)
    };
    let own_neighbour = adjacent.iter().any(|s| s.own == me);
    if !own_neighbour && !all_units.iter().any(|u| near(u)) {
        return format!("a You are not adjacent to {}\n", here(tx, ty));
    }

    let def_mil = target.items.get(Item::Milit) as i32;
    let def_name = def_nat.as_ref().map(|n| n.name.clone()).unwrap_or_else(|| "unowned".into());
    out.push_str(&format!(
        "1 {} is a {}% {} {} with approximately {} military.\n",
        here(tx, ty), round_by(target.effic as i32, 10), def_name, dchr.name,
        round_by(def_mil, 10)
    ));

    // ── Mil from our sectors (ref: ask_off, get_mob_support) ──
    let per_mil = att_mobcost(&target, me, MobType::Move);
    let mut sources: Vec<Source> = Vec::new();
    let mut avail: Vec<i32> = Vec::new();
    for s in adjacent.iter().filter(|s| s.own == me) {
        let troops = (s.items.get(Item::Milit) as i32 - 1).max(0);
        if troops == 0 {
            continue;
        }
        let support = if per_mil < 0.0 || s.mobil <= 0 { 0 } else { (s.mobil as f64 / per_mil) as i32 };
        if support < troops && s.mobil > 0 && per_mil >= 0.0 {
            out.push_str(&format!(
                "1 Sector {} has {} mobility which can only support {} mil,\n",
                here(s.x, s.y), s.mobil, support.max(0)
            ));
        }
        avail.push(troops.min(support).max(0));
        sources.push(Source { sect: s.clone(), troops: 0, mobcost: 0 });
    }
    let take = spread(mil_req, &avail);
    for (src, n) in sources.iter_mut().zip(take) {
        src.troops = n;
        if n > 0 {
            src.mobcost = ((n as f64 * per_mil) as i32).max(1);
        }
    }

    // ── Units next door (ref: ask_olist for A_ATTACK) ──
    let lmm = ctx.config.rates.land_mob_max;
    let mut olist: Vec<Fighter> = Vec::new();
    let mut srng = StdRng::from_entropy();
    if unit_spec != "none" {
        for u in all_units.iter().filter(|u| near(u) && land_spec_matches(unit_spec, u)) {
            let Some(c) = lchr(u) else { continue };
            if c.flags.contains(LandChrFlags::SUPPLY) || u.effic < LAND_MIN_EFF {
                continue;
            }
            let pathcost = att_mobcost(&target, me, lnd_mobtype(c));
            let mobcost = lnd_pathcost(u, c, pathcost);
            if pathcost < 0.0 {
                continue;
            }
            if pathcost < 1.0 {
                if u.mobil <= 0 {
                    out.push_str(&format!("1 {} is out of mobility\n", prland(u)));
                    continue;
                }
            } else {
                let req = lmm.min(mobcost.ceil() as i32);
                if (u.mobil as i32) < req {
                    out.push_str(&format!(
                        "1 {} does not have enough mobility ({req} needed)\n", prland(u)
                    ));
                    continue;
                }
            }
            let val = attack_val(Mode::Attack, u);
            if val < 1.0 {
                out.push_str(&format!("1 {} has no offensive strength\n", prland(u)));
                continue;
            }
            let mut u = u.clone();
            if !lnd_supply_all(ctx, &mut u, &mut srng).await {
                out.push_str(&format!("1 {} is out of supply, and cannot attack\n", prland(&u)));
                continue;
            }
            out.push_str(&format!("1 {} has a base attack value of {:.0}\n", prland(&u), val));
            let stand = adjacent.iter().find(|s| s.x == u.x && s.y == u.y);
            let eff = stand.map_or(1.0, |s| attack_eff(s, me));
            olist.push(Fighter::new(u, eff, mobcost));
        }
    }

    let mut off = Side {
        sources: sources.iter().map(|s| Troops { troops: s.troops, eff: attack_eff(&s.sect, me) }).collect(),
        units: olist,
    };
    let initial = ototal(Mode::Attack, &off);
    if initial <= 0 {
        if def_own != 0 {
            let body = format!("{} considered attacking you @{}\n", ctx.nat.name, def_xy_of(&def_nat, ctx, tx, ty));
            let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
        }
        out.push_str("1 No troops for attack...\n0 attack\n");
        return out;
    }
    out.push_str(&format!("1 \n1              Initial attack strength: {initial:>8}\n"));

    // ── Defence ──
    let dlist: Vec<Fighter> = supplied_defenders(ctx, all_units.iter()
        .filter(|u| def_own != 0 && u.own == def_own && u.x == tx && u.y == ty
            && u.ship < 0 && u.carried_by_land < 0), &mut srng).await;
    let mut def = Side {
        sources: vec![Troops { troops: def_mil, eff: sector_strength(&target) }],
        units: dlist,
    };
    let def_xy = |x: Coord, y: Coord| def_xy_of(&def_nat, ctx, x, y);
    let engineers = off.units.iter().any(|f| lchr(&f.unit).is_some_and(|c| c.flags.contains(LandChrFlags::ENGINEER)));
    let mines = mine_dsupport(&target, ctx.cnum, engineers);
    if mines > 0.0 {
        out.push_str(&format!("1 Defending mines add {mines:.2}\n"));
    }
    let env = FightEnv {
        mode: Mode::Attack,
        land_mob_max: lmm,
        retreat_sects: &adjacent,
        def_xy: &def_xy,
        dsupport: 1.0 + mines,
    };

    let a_bodies = off.bodies();
    let d_bodies = def.bodies();
    let (o, d) = (ototal(Mode::Attack, &off), dtotal_supported(&def, &env));
    out.push_str(&format!("1                Final attack strength: {o:>8}\n"));
    out.push_str(&format!("1               Final defense strength: {d:>8}\n"));
    out.push_str(&format!("1                           Final odds: {:>8}%\n", (calcodds(o, d) * 100.0) as i32));

    let mut rng = StdRng::from_entropy();
    let res = fight(&mut off, &mut def, &env, &mut rng);
    for line in res.tally.lines() {
        out.push_str(&format!("1 {line}\n"));
    }
    for m in &res.att_msgs {
        out.push_str(&format!("1 {m}\n"));
    }
    let mut def_tel = String::new();
    for m in &res.def_msgs {
        out.push_str(&format!("1 {m}\n"));
        def_tel.push_str(m);
        def_tel.push('\n');
    }

    // ── Defender aftermath ──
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
    if a_bodies > 0 && res.a_cas > 0 {
        takemob(&mut off.units, res.a_cas as f64 / a_bodies as f64);
    }
    target.effic = eff_damage(target.effic as i32, (res.d_cas + res.a_cas) / 10) as i8;
    for f in &def.units {
        let _ = land_units::put(ctx.db, &f.unit).await;
    }

    // ── Our sectors pay in mil and mobility (ref: att_fight, put_combat) ──
    for (src, t) in sources.iter_mut().zip(&off.sources) {
        let lost = src.troops - t.troops;
        if lost > 0 {
            let mil = src.sect.items.get(Item::Milit) as i32;
            let mob = src.sect.mobil as i32;
            if mil > 0 && mob > 0 {
                let newmob = damage(mob, 100 * lost / mil);
                src.mobcost += (mob - newmob).min(20);
            }
            src.sect.items.add(Item::Milit, -(lost as i16));
        }
        src.troops = t.troops;
        src.sect.mobil = (src.sect.mobil as i32 - src.mobcost).max(-127) as i8;
    }

    out.push_str(&format!("1 - Casualties -\n1      Yours: {}\n1     Theirs: {}\n", res.a_cas, res.d_cas));

    let (verb, action) = if res.success {
        (if def_own != 0 { NewsVerb::WonSect } else { NewsVerb::TookUnocc }, "taking")
    } else {
        (NewsVerb::SctLose, "attacking")
    };
    let _ = news::add_news(ctx.db, me, verb as u8, def_own, 1).await;
    if def_own != 0 {
        let body = format!(
            "{} lost {} troops {} {}\nWe lost {} troops defending\n{}",
            ctx.nat.name, res.a_cas, action, def_xy(tx, ty), res.d_cas, def_tel
        );
        let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
    }

    let mut units = off.units;
    if !res.success {
        out.push_str("1 You have been defeated!\n");
        for f in &units {
            let _ = land_units::put(ctx.db, &f.unit).await;
        }
        for s in &sources {
            let _ = sectors::put(ctx.db, &s.sect).await;
        }
        let _ = sectors::put(ctx.db, &target).await;
        out.push_str("0 attack\n");
        return out;
    }
    out.push_str(&format!("1 We have captured {}, sir!\n", here(tx, ty)));

    // ── Occupy (ref: take_def) ──
    let moving_units = !matches!(move_req, Amount::Some(0));
    let occupier = sources.iter_mut().find(|s| s.troops > 0 && s.sect.mobil > 0);
    let mut unit_in: Option<usize> = None;
    if let Some(src) = occupier {
        src.troops -= 1;
        src.sect.items.add(Item::Milit, -1);
        target.items.add(Item::Milit, 1);
        out.push_str(&format!("1 1 mil from {} moves into {}\n", here(src.sect.x, src.sect.y), here(tx, ty)));
    } else if let Some(i) = units.iter().position(|f| !f.out) {
        let u = &mut units[i].unit;
        move_in_mob(u, &target, me);
        u.x = tx;
        u.y = ty;
        out.push_str(&format!("1 {} moves in to occupy {}\n", prland(u), here(tx, ty)));
        unit_in = Some(i);
    } else {
        out.push_str(&format!("1 {} left unoccupied\n", here(tx, ty)));
        if def_own != 0 {
            let body = format!("No enemy troops moved into {} so you still own it!\n", def_xy(tx, ty));
            let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
        }
        for f in &units {
            let _ = land_units::put(ctx.db, &f.unit).await;
        }
        for s in &sources {
            let _ = sectors::put(ctx.db, &s.sect).await;
        }
        let _ = sectors::put(ctx.db, &target).await;
        out.push_str("0 attack\n");
        return out;
    }

    let rng_n = rng.gen_range(0..100);
    let def_hap = def_nat.as_ref().map(|n| n.happiness).unwrap_or(0.0);
    takeover_sector(&mut target, me, hap_fact(ctx.nat.happiness, def_hap), rng_n);
    take_contents(ctx, tx, ty, def_own, &mut rng).await;

    // ── Move in (ref: ask_move_in, ask_move_in_off) ──
    let room: Vec<i32> = sources.iter().map(|s| {
        if s.troops <= 0 || s.sect.mobil <= 0 || per_mil <= 0.0 { 0 }
        else { s.troops.min((s.sect.mobil as f64 / per_mil) as i32) }
    }).collect();
    let moves = spread(move_req, &room);
    for (src, n) in sources.iter_mut().zip(moves) {
        if n <= 0 {
            continue;
        }
        let cost = ((n as f64 * per_mil) as i32).max(1);
        src.sect.mobil = (src.sect.mobil as i32 - cost.min(src.sect.mobil as i32)) as i8;
        src.sect.items.add(Item::Milit, -(n as i16));
        target.items.add(Item::Milit, n as i16);
        out.push_str(&format!("1 {n} mil move in from {}\n", here(src.sect.x, src.sect.y)));
    }
    for (i, f) in units.iter_mut().enumerate() {
        if !f.out && Some(i) != unit_in {
            let u = &mut f.unit;
            if moving_units {
                move_in_mob(u, &target, me);
                u.x = tx;
                u.y = ty;
                out.push_str(&format!("1 {} now occupies {}\n", prland(u), here(tx, ty)));
            } else {
                out.push_str(&format!("1 {} stays in {}\n", prland(u), here(u.x, u.y)));
            }
        }
        let _ = land_units::put(ctx.db, &f.unit).await;
    }
    for s in &sources {
        let _ = sectors::put(ctx.db, &s.sect).await;
    }
    let _ = sectors::put(ctx.db, &target).await;

    let held = target.items.get(Item::Milit);
    if held > 0 {
        out.push_str(&format!("1 {held} of your troops now occupy {}\n", here(tx, ty)));
    }
    out.push_str("0 attack\n");
    out
}

fn def_xy_of(def_nat: &Option<empire_types::nation::Nation>, ctx: &CmdCtx<'_>, x: Coord, y: Coord) -> String {
    match def_nat {
        Some(n) => crate::subs::geo::format_xy(n, x, y, ctx.world_x, ctx.world_y),
        None => format!("{x},{y}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spread_takes_from_the_biggest_first() {
        assert_eq!(spread(Amount::Some(30), &[10, 25, 5]), vec![5, 25, 0]);
        assert_eq!(spread(Amount::All, &[10, 25, 5]), vec![10, 25, 5]);
        assert_eq!(spread(Amount::Some(0), &[10, 25]), vec![0, 0]);
    }
}
