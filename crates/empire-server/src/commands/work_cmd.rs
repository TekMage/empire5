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
// Ported from: src/lib/commands/work.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Steve McClure, 1998

// "work" <units> <mobility> — engineers spend mobility to build up the
// efficiency of the sector they're in (or tear it down toward its new
// designation), like a sector's own workforce does at the update.

use rand::{Rng, SeedableRng};
use rand::rngs::StdRng;

use empire_db::{land_units, nations, sectors};
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::sector_chr::SectorChr;

use super::ctx::CmdCtx;
use crate::subs::lndsub::land_spec_matches;
use crate::update::build_eff;

/// ref: c_work()
pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: work <units> <mobility to use>\n".to_string();
    }
    let lmm = ctx.config.rates.land_mob_max;
    let amount: i32 = match parts[1].parse() {
        Ok(n) if (0..=lmm).contains(&n) => n,
        _ => return format!("a Mobility used must be from 0 to {lmm}\n"),
    };
    let all = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let money = match nations::get(ctx.db, ctx.cnum as i32).await {
        Ok(Some(n)) => n.money as f64,
        _ => ctx.nat.money as f64,
    };
    let mut spent = 0.0;
    let mut rng = StdRng::from_entropy();
    let mut out = String::new();
    let mut nunits = 0;
    for mut u in all.into_iter().filter(|u| u.own == ctx.cnum && land_spec_matches(parts[0], u)) {
        let Some(lchr) = LandChr::for_type(u.land_type as usize) else { continue };
        if !lchr.flags.contains(LandChrFlags::ENGINEER) {
            continue;
        }
        let name = format!("{} #{}", lchr.name, u.uid);
        if u.ship >= 0 || u.carried_by_land >= 0 {
            out.push_str(&format!("1 {name} is on a {}\n", if u.ship >= 0 { "ship" } else { "land unit" }));
            continue;
        }
        if u.mobil <= 0 {
            out.push_str(&format!("1 {name} has no mobility!\n"));
            continue;
        }
        let Ok(Some(mut sect)) = sectors::get_at(ctx.db, u.x, u.y).await else { continue };
        let xy = ctx.format_xy(sect.x, sect.y);
        if sect.effic >= 100 && sect.sector_type == sect.new_type {
            out.push_str(&format!("1 Nothing to do for {name} in {xy}\n"));
            continue;
        }
        // Each 6 mobility at 100% efficiency is one unit of work.
        let eff_amt = (u.mobil as i32).min(amount);
        let w = eff_amt * u.effic as i32 / 600;
        if w < 1 {
            out.push_str(&format!(
                "1 {name} doesn't work enough to change efficiency (try increasing amount)\n"
            ));
            continue;
        }
        let (old_eff, old_type, old_avail) = (sect.effic, sect.sector_type, sect.avail);
        sect.avail = w as i16;
        let dchr = SectorChr::for_type(sect.sector_type);
        let cost = build_eff(&mut sect, dchr);
        sect.avail = old_avail;
        if sect.effic == old_eff && sect.sector_type == old_type {
            out.push_str(&format!("1 {name} can't change efficiency in {xy}\n"));
            continue;
        }
        if spent + cost > money {
            out.push_str(&format!("1 You can't afford to work that much in {xy}!\n"));
            break;
        }
        spent += cost;
        u.mission = 0;
        let mob = w as f64 * 600.0 / u.effic as f64;
        let mob = mob.floor() as i32 + i32::from(rng.gen::<f64>() < mob.fract());
        u.mobil = (u.mobil as i32 - mob) as i8;
        nunits += 1;
        out.push_str(&format!(
            "1 {name} {} efficiency at {xy} to {}\n",
            if sect.sector_type == sect.new_type && old_type == sect.new_type { "raised" } else { "lowered" },
            sect.effic
        ));
        let _ = land_units::put(ctx.db, &u).await;
        let _ = sectors::put(ctx.db, &sect).await;
    }
    if spent > 0.0 {
        if let Ok(Some(mut nat)) = nations::get(ctx.db, ctx.cnum as i32).await {
            nat.money = (nat.money as f64 - spent).round() as i32;
            let _ = nations::put(ctx.db, &nat).await;
        }
    }
    if nunits == 0 {
        out.push_str(&format!("a {}: No unit(s)\n", parts[0]));
        return out;
    }
    out.push_str(&format!("1 {nunits} unit{}\n0 work\n", if nunits == 1 { "" } else { "s" }));
    out
}
