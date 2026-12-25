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
// Ported from: src/lib/commands/laun.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Ken Stevens, 1995
//    Steve McClure, 1996-2000

// "launch" / "lnch" command — launch a missile or satellite at a target
// sector.
//
// Usage: launch PLANE-SPEC TARGET-SECT [y|n]
//
// Missiles (MISSILE flag): single-use, gone after launch.  They may blow
// up on the pad; sector missiles face the target's ABMs and then always
// hit, damaging the sector and what's in it; marine missiles (Harpoon)
// target a ship number, face anti-missile ships, then roll to hit.
// Anti-sats (MISSILE + SATELLITE) target a satellite number.  SAMs and
// ABMs can't be launched by hand: they fire themselves.  See mslsub.rs.
//
// Satellites (SATELLITE flag, not MISSILE): the 3rd arg is required —
// "y" for geostationary orbit (stays put), "n" for a moving orbit.
// Launch can fail outright (booster failure) or drift one hex off
// target, both effic/tech-dependent (see subs::satsub). A successful
// launch positions the plane over the target and marks it in orbit; it
// becomes usable once its mobility fully regenerates (see 'satellite').
//
// PLANE-SPEC accepts a uid, a uid range, a comma list, "*", "~" (planes
// with no wing assigned), or a single letter naming a wing.

use rand::{Rng, SeedableRng};
use rand::rngs::StdRng;

use empire_db::{news, planes, sectors, ships, telegrams};
use empire_types::news::NewsVerb;
use empire_types::plane::{Plane, PlaneFlags};
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;
use crate::subs::geo::{map_dist, x_norm, y_norm, DIROFF, DIR_FIRST, DIR_LAST};
use crate::subs::aircombat::pln_def;
use crate::subs::mslsub::{
    at_sea, launch_explodes, SECT_HARDTARGET, launch_site, msl_intercept, pln_damage, pln_hitchance, sectdamage,
    shp_hardtarget, shp_missile_defense,
};
use crate::subs::plnsub::{pln_range, plane_spec_matches};
use crate::subs::shpsub::shp_damage;
use crate::subs::satsub::{sat_drift_chance, sat_is_in_orbit, sat_launch_failure_chance};

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: launch PLANE-SPEC TARGET [y|n]\n".to_string();
    }
    let plane_spec = parts[0];
    let target_arg = parts[1];
    let geostationary_arg = parts.get(2).copied();

    let all_planes = match planes::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let chrs = PlaneChr::all();
    let candidates: Vec<_> = all_planes
        .into_iter()
        .filter(|p| p.own == ctx.cnum && p.effic > 0 && plane_spec_matches(plane_spec, p))
        .collect();
    if candidates.is_empty() {
        return "a No planes match that specification.\n".to_string();
    }

    let mut out = String::new();
    let mut rng = StdRng::from_entropy();
    for missile in candidates {
        let Some(chr) = chrs.get(missile.plane_type as usize) else { continue };
        let f = chr.flags;
        let name = format!("{} #{}", chr.name, missile.uid);
        if !f.intersects(PlaneChrFlags::MISSILE | PlaneChrFlags::SATELLITE) {
            out.push_str(&format!("1 {name} isn't a missile!\n"));
            continue;
        }
        if f.contains(PlaneChrFlags::FIGHTER) {
            out.push_str(&format!(
                "1 {name} is a surface-to-air missile!  It fires itself at planes over its sector.\n"
            ));
            continue;
        }
        if f.contains(PlaneChrFlags::ABM) {
            out.push_str(&format!(
                "1 {name} is an anti-ballistic-missile missile!  It fires itself at incoming missiles.\n"
            ));
            continue;
        }
        if missile.flags.contains(PlaneFlags::LAUNCHED) {
            out.push_str(&format!("1 {name} already in orbit!\n"));
            continue;
        }
        if missile.effic < 40 {
            out.push_str(&format!("1 {name} is damaged ({}%)\n", missile.effic));
            continue;
        }
        // Fuel from its base (satellites burn petrol).  ref: msl_equip()
        let mut one = vec![missile];
        out.push_str(&crate::subs::plnsub::pln_fuel(ctx.db, &mut one, false).await);
        let Some(missile) = one.pop() else { continue };
        out.push_str(&format!(
            "1 {name} at {}; range {}, eff {}%\n",
            ctx.format_xy(missile.x, missile.y), pln_range(&missile, chr), missile.effic
        ));

        if !f.contains(PlaneChrFlags::SATELLITE) {
            launch_missile(missile, chr, target_arg, ctx, &mut rng, &mut out).await;
        } else if f.contains(PlaneChrFlags::MISSILE) {
            launch_asat(missile, chr, target_arg, ctx, &mut rng, &mut out).await;
        } else {
            let Some((rx, ry)) = parse_rel_xy(target_arg) else {
                out.push_str("1 Bad sector designation!\n");
                continue;
            };
            launch_satellite(
                missile, chr, ctx.x_abs(rx), ctx.y_abs(ry), geostationary_arg, ctx, &mut rng, &mut out,
            ).await;
        }
    }
    out.push_str("0 launch\n");
    out
}

/// A missile is used up whatever happens.
async fn spend(ctx: &CmdCtx<'_>, p: &Plane) {
    let _ = planes::delete(ctx.db, p.uid).await;
}

/// Launch: report the site, maybe blow up.  Returns (ok, sublaunch).
/// ref: msl_launch()
async fn liftoff(ctx: &CmdCtx<'_>, p: &Plane, what: &str, rng: &mut StdRng, out: &mut String) -> (bool, bool) {
    let (site, sub) = launch_site(ctx.db, p).await;
    out.push_str(&format!("1 Preparing to launch at {what}\n1 \tLaunching from {site} at {}\n",
        ctx.format_xy(p.x, p.y)));
    if launch_explodes(p, rng) {
        let from = if sub { "in hatch" } else if p.ship >= 0 { "on deck" }
            else if p.harden > 0 { "in silo" } else { "on launch pad" };
        out.push_str(&format!("1 KABOOOOM!  Missile explodes {from}!\n"));
        return (false, sub);
    }
    out.push_str("1 \tSHWOOOOOSH!  Missile launched!\n");
    (true, sub)
}

/// Fire a missile at a sector, or a marine missile at a ship.
/// ref: launch_missile() in laun.c
async fn launch_missile(
    missile: Plane,
    chr: &PlaneChr,
    target_arg: &str,
    ctx: &CmdCtx<'_>,
    rng: &mut StdRng,
    out: &mut String,
) {
    let marine = chr.flags.contains(PlaneChrFlags::MARINE);
    let range = pln_range(&missile, chr);
    let (wx, wy) = (ctx.world_x, ctx.world_y);

    if marine {
        // Target is a ship number.
        let Ok(uid) = target_arg.parse::<i32>() else {
            out.push_str("1 Missile designed to attack ships!  Give a ship number.\n");
            return;
        };
        let Ok(Some(ship)) = ships::get(ctx.db, uid).await else {
            out.push_str("1 Bad ship number!\n");
            return;
        };
        let Some(mc) = ShipChr::for_type(ship.ship_type as usize) else { return };
        if ship.own == 0 || mc.flags.contains(ShipChrFlags::SUBMARINE) {
            out.push_str("1 Bad ship number!\n");
            return;
        }
        if map_dist(missile.x, missile.y, ship.x, ship.y, wx, wy) > range {
            out.push_str("1 Range too great; try again!\n");
            return;
        }
        let what = format!("{} #{} in {}", mc.name, ship.uid, ctx.format_xy(ship.x, ship.y));
        let (ok, sub) = liftoff(ctx, &missile, &what, rng, out).await;
        spend(ctx, &missile).await;
        if !ok {
            return;
        }
        let tel_head = format!("Incoming {} missile sighted at {}...\n",
            if sub { "sub-launched".to_string() } else { ctx.nat.name.clone() },
            ctx.xy_for(ship.own, ship.x, ship.y).await);
        if shp_missile_defense(ctx, ship.x, ship.y, ctx.cnum, pln_def(&missile, chr), wx, wy, rng, out)
            .await.is_some()
        {
            let _ = telegrams::send(ctx.db, ship.own, 0, telegrams::TEL_NORM,
                &format!("{tel_head}...shot down by anti-missile fire!\n")).await;
            return;
        }
        // Re-read: it may have spent shells defending.
        let Ok(Some(mut ship)) = ships::get(ctx.db, uid).await else { return };
        let hard = shp_hardtarget(&ship, mc, at_sea(ctx.db, ship.x, ship.y).await);
        let h = pln_hitchance(&missile, chr, hard, true);
        let hit = rng.gen_range(0..100) < h;
        out.push_str(&format!("1 \t{h}% hit chance...{}\n", if hit { "HIT!" } else { "miss" }));
        if !hit {
            out.push_str("1 splash\n");
            let _ = telegrams::send(ctx.db, ship.own, 0, telegrams::TEL_NORM,
                &format!("{tel_head}...Incoming missile missed\n")).await;
            return;
        }
        let dam = pln_damage(&missile, chr, false, rng);
        let before = ship.effic;
        let sunk = shp_damage(&mut ship, dam, mc.armor);
        out.push_str(&format!("1 {what}: {dam} damage, efficiency {before}% -> {}%\n", ship.effic));
        if sunk {
            out.push_str(&format!("1 {} #{} sunk!\n", mc.name, ship.uid));
        }
        let verb = if sub { NewsVerb::ShpSmiss } else { NewsVerb::ShpMiss };
        let (actor, victim) = if sub { (ship.own, 0) } else { (ctx.cnum, ship.own) };
        let _ = news::add_news(ctx.db, actor, verb as u8, victim, 1).await;
        let _ = telegrams::send(ctx.db, ship.own, 0, telegrams::TEL_NORM,
            &format!("{tel_head}...Incoming missile HIT {} #{} for {dam}!\n", mc.name, ship.uid)).await;
        let _ = ships::put(ctx.db, &ship).await;
        return;
    }

    // Target is a sector.
    let Some((rx, ry)) = parse_rel_xy(target_arg) else {
        out.push_str("1 Not a sector!\n");
        return;
    };
    let (tx, ty) = (ctx.x_abs(rx), ctx.y_abs(ry));
    if map_dist(missile.x, missile.y, tx, ty, wx, wy) > range {
        out.push_str("1 Range too great; try again!\n");
        return;
    }
    let Ok(Some(sect)) = sectors::get_at(ctx.db, tx, ty).await else { return };
    let (ok, sub) = liftoff(ctx, &missile, &format!("sector {}", ctx.format_xy(tx, ty)), rng, out).await;
    spend(ctx, &missile).await;
    if !ok {
        return;
    }
    let victim = sect.own;
    let their_xy = ctx.xy_for(victim, tx, ty).await;
    if victim != 0 {
        let _ = telegrams::send(ctx.db, victim, 0, telegrams::TEL_NORM, &format!(
            "Incoming {} missile sighted at {their_xy}...\n",
            if sub { "sub-launched".to_string() } else { ctx.nat.name.clone() })).await;
    }
    if let Some(def) = msl_intercept(ctx.db, &missile, PlaneChrFlags::ABM, tx, ty, victim, wx, wy, rng, out).await {
        let (verb, v) = if sub { (NewsVerb::NukeSstop, 0) } else { (NewsVerb::NukeStop, ctx.cnum) };
        let _ = news::add_news(ctx.db, def, verb as u8, v, 1).await;
        return;
    }
    let h = pln_hitchance(&missile, chr, SECT_HARDTARGET, false);
    out.push_str(&format!("1 \t{h}% hit chance...HIT!\n"));
    let dam = pln_damage(&missile, chr, true, rng);
    // Re-read: things may have changed.
    let Ok(Some(mut sect)) = sectors::get_at(ctx.db, tx, ty).await else { return };
    let pct = sectdamage(ctx.db, &mut sect, dam).await;
    out.push_str(&format!("1 did {pct}% damage in {}\n", ctx.format_xy(tx, ty)));
    let _ = sectors::put(ctx.db, &sect).await;
    if victim != 0 {
        let verb = if sub { NewsVerb::SctSmiss } else { NewsVerb::SctMiss };
        let (actor, v) = if sub { (victim, 0) } else { (ctx.cnum, victim) };
        let _ = news::add_news(ctx.db, actor, verb as u8, v, 1).await;
        let _ = telegrams::send(ctx.db, victim, 0, telegrams::TEL_NORM, &format!(
            "{} missile attack did {pct}% damage in {their_xy}\n",
            if sub { "Sub".to_string() } else { ctx.nat.name.clone() })).await;
    }
}

/// Fire an anti-sat at a satellite in orbit.  ref: launch_as()
async fn launch_asat(
    missile: Plane,
    chr: &PlaneChr,
    target_arg: &str,
    ctx: &CmdCtx<'_>,
    rng: &mut StdRng,
    out: &mut String,
) {
    let chrs = PlaneChr::all();
    let sat = match target_arg.parse::<i32>() {
        Ok(uid) => planes::get(ctx.db, uid).await.ok().flatten(),
        Err(_) => None,
    };
    let Some(mut sat) = sat.filter(|s| {
        s.own != 0 && chrs.get(s.plane_type as usize).is_some_and(|c| sat_is_in_orbit(s, c))
    }) else {
        out.push_str("1 No such satellite exists!\n");
        return;
    };
    if map_dist(missile.x, missile.y, sat.x, sat.y, ctx.world_x, ctx.world_y) > pln_range(&missile, chr) {
        out.push_str("1 Range too great!\n");
        return;
    }
    let sc = &chrs[sat.plane_type as usize];
    let (ok, _) = liftoff(ctx, &missile, &format!("{} #{}", sc.name, sat.uid), rng, out).await;
    spend(ctx, &missile).await;
    if !ok {
        return;
    }
    let h = pln_hitchance(&missile, chr, pln_def(&sat, sc), false);
    let hit = rng.gen_range(0..100) < h;
    out.push_str(&format!("1 \t{h}% hit chance...{}\n", if hit { "HIT!" } else { "miss" }));
    if hit {
        out.push_str("1 Satellite shot down\n");
        let _ = telegrams::send(ctx.db, sat.own, 0, telegrams::TEL_NORM, &format!(
            "{} anti-sat destroyed {} #{} over {}\n", ctx.nat.name, sc.name, sat.uid,
            ctx.xy_for(sat.own, sat.x, sat.y).await)).await;
        let _ = news::add_news(ctx.db, ctx.cnum, NewsVerb::SatKill as u8, sat.own, 1).await;
        sat.effic = 0;
        let _ = planes::delete(ctx.db, sat.uid).await;
    }
}

/// New satellite-placement path. Mirrors launch_sat() in laun.c.
#[allow(clippy::too_many_arguments)]
async fn launch_satellite(
    mut plane: empire_types::plane::Plane,
    chr: &PlaneChr,
    tx: i16, ty: i16,
    geostationary_arg: Option<&str>,
    ctx: &CmdCtx<'_>,
    rng: &mut StdRng,
    out: &mut String,
) {
    if sat_is_in_orbit(&plane, chr) {
        out.push_str(&format!("1 Plane #{}: already in orbit!\n", plane.uid));
        return;
    }
    if plane.effic < 40 {
        out.push_str(&format!(
            "1 Plane #{}: is damaged ({}%)\n", plane.uid, plane.effic
        ));
        return;
    }
    let Some(geo) = geostationary_arg else {
        out.push_str("1 Satellite launch requires a geostationary orbit? argument (y/n)\n");
        return;
    };
    let synchronous = matches!(geo, "y" | "Y" | "yes");

    let dist = map_dist(plane.x, plane.y, tx, ty, ctx.world_x, ctx.world_y);
    if dist > pln_range(&plane, chr) {
        out.push_str("1 Range too great; try again!\n");
        return;
    }
    out.push_str("1 3... 2... 1... Blastoff!!!\n");

    if rng.gen::<f64>() < sat_launch_failure_chance(plane.effic) {
        out.push_str("1 KABOOOOM!  Range safety officer detonates booster!\n");
        plane.effic = 0;
        let _ = planes::put(ctx.db, &plane).await;
        return;
    }

    let mut sx = tx;
    let mut sy = ty;
    if rng.gen::<f64>() < sat_drift_chance(plane.tech as f64, plane.effic) {
        let dir = rng.gen_range(DIR_FIRST..=DIR_LAST);
        let (dx, dy) = DIROFF[dir];
        sx = x_norm(tx + dx, ctx.world_x);
        sy = y_norm(ty + dy, ctx.world_y);
        out.push_str("1 Your trajectory was a little off.\n");
    }

    // Broadcast news of the launch — no specific victim, always filed
    // (unlike most news calls this session, victim=0 is intentional here).
    let _ = news::add_news(ctx.db, ctx.cnum, NewsVerb::Launch as u8, 0, 1).await;

    // The sector's owner (or allies) may shoot it down on the way up.
    // ref: msl_asat_intercept()
    let below = sectors::get_at(ctx.db, sx, sy).await.ok().flatten().map_or(0, |s| s.own);
    if below != 0 && below != ctx.cnum {
        let _ = telegrams::send(ctx.db, below, 0, telegrams::TEL_NORM, &format!(
            "{} has positioned a satellite over {}\n", ctx.nat.name, ctx.xy_for(below, sx, sy).await)).await;
    }
    if let Some(def) = msl_intercept(ctx.db, &plane, PlaneChrFlags::SATELLITE, sx, sy, below,
        ctx.world_x, ctx.world_y, rng, out).await
    {
        let _ = news::add_news(ctx.db, def, NewsVerb::SatKill as u8, ctx.cnum, 1).await;
        let _ = planes::delete(ctx.db, plane.uid).await;
        return;
    }

    plane.x = sx;
    plane.y = sy;
    plane.flags.insert(PlaneFlags::LAUNCHED);
    if synchronous {
        plane.flags.insert(PlaneFlags::SYNCHRONOUS);
    } else {
        plane.flags.remove(PlaneFlags::SYNCHRONOUS);
    }
    plane.mobil = (plane.mobil as i32 - dist).max(0) as i8;
    plane.ship = -1;
    plane.land = -1;

    let plane_mob_max = ctx.config.rates.plane_mob_max;
    let ready_in = (plane_mob_max - plane.mobil as i32).max(0);

    out.push_str(&format!(
        "1 {} positioned over {}, will be ready for use in {} time units\n",
        chr.name, ctx.format_xy(sx, sy), ready_in
    ));

    if let Err(e) = planes::put(ctx.db, &plane).await {
        out.push_str(&format!("1 Warning: satellite save error: {e}\n"));
    }
}
