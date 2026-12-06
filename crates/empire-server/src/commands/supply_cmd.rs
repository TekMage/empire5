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
// Ported from: src/lib/commands/supp.c
// Known contributors to the original:
//    Steve McClure, 1998

// "supply" <units> — have land units draw one update's food and one
// shot's shells from the supply network (see subs/supply.rs).

use rand::rngs::StdRng;
use rand::SeedableRng;

use empire_db::land_units;
use empire_types::land_chr::LandChr;

use super::ctx::CmdCtx;
use crate::subs::lndsub::land_spec_matches;
use crate::subs::supply::lnd_supply_all;

/// ref: c_supply()
pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let spec = args.split_whitespace().next().unwrap_or("");
    if spec.is_empty() {
        return "a Usage: supply <units>\n".to_string();
    }
    let all = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let mut rng = StdRng::from_entropy();
    let mut out = String::new();
    let mut n = 0;
    for u in all.into_iter().filter(|u| u.own == ctx.cnum && u.own != 0 && land_spec_matches(spec, u)) {
        // Re-read: an earlier unit's draw may have come from this one.
        let Ok(Some(mut u)) = land_units::get(ctx.db, u.uid).await else { continue };
        n += 1;
        let name = LandChr::for_type(u.land_type as usize).map_or("unit", |c| c.name);
        if lnd_supply_all(ctx, &mut u, &mut rng).await {
            out.push_str(&format!("1 {name} #{} has supplies\n", u.uid));
        } else {
            out.push_str(&format!("1 {name} #{} is out of supply\n", u.uid));
        }
    }
    if n == 0 {
        return format!("a {spec}: No unit(s)\n");
    }
    out.push_str(&format!("1 {n} unit{}\n0 supply\n", if n == 1 { "" } else { "s" }));
    out
}
