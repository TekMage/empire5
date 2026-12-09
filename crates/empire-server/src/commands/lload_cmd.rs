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
// Ported from: src/lib/commands/load.c (c_lload, load_comm_land,
// load_land_land, load_plane_land)

// "lload"/"lunload" — load goods, land units or planes onto land units.
//
//   lload <commodity> <unit-spec> <amount>
//   lload land  <unit-spec> <unit-spec>
//   lload plane <unit-spec> <plane-spec>
//
// Goods move between the unit and the sector it stands in.  A negative
// amount means "make the unit hold exactly this many".  Units ride
// units with land-unit room (trains); xlight planes ride units with
// xlight room (trains, radar units).

use empire_db::{land_units, planes, sectors};
use empire_types::commodity::Item;

/// Most of one commodity a sector holds.  ref: ITEM_MAX
const ITEM_MAX: i32 = 9999;
use empire_types::land::LandUnit;
use empire_types::land_chr::LandChr;
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};

use super::ctx::CmdCtx;
use super::load_cmd::{land_loadable, parse_item_name};
use crate::subs::lndsub::land_spec_matches;
use crate::subs::plnsub::plane_spec_matches;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    run_inner(args, ctx, false).await
}

pub async fn run_unload(args: &str, ctx: &CmdCtx<'_>) -> String {
    run_inner(args, ctx, true).await
}

fn lname(u: &LandUnit) -> String {
    let n = LandChr::for_type(u.land_type as usize).map_or("unit", |c| c.name);
    format!("{n} #{}", u.uid)
}

async fn run_inner(args: &str, ctx: &CmdCtx<'_>, unload: bool) -> String {
    let cmd = if unload { "lunload" } else { "lload" };
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 3 {
        return format!(
            "a Usage: {cmd} <commodity> <units> <amount>\n\
             a        {cmd} land <units> <units>\n\
             a        {cmd} plane <units> <planes>\n"
        );
    }
    let what = parts[0].to_ascii_lowercase();
    let mut all_units = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let carriers: Vec<usize> = (0..all_units.len())
        .filter(|&i| {
            let u = &all_units[i];
            u.own != 0 && (u.own == ctx.cnum || ctx.is_deity) && land_spec_matches(parts[1], u)
        })
        .collect();

    let mut out = String::new();
    let mut nunits = 0;
    for ci in carriers {
        let ok = if what.starts_with("land") {
            lload_land(ctx, &mut all_units, ci, parts[2], unload, &mut out).await
        } else if what.starts_with("plane") {
            lload_plane(ctx, &all_units[ci].clone(), parts[2], unload, &mut out).await
        } else {
            let item = match Item::from_mnemonic(what.chars().next().unwrap_or(' '))
                .filter(|_| what.len() == 1)
                .or_else(|| parse_item_name(&what))
            {
                Some(i) => i,
                None => return format!("a Can't {}load '{}'\n", if unload { "un" } else { "" }, parts[0]),
            };
            let amount: i32 = match parts[2].parse() {
                Ok(n) => n,
                Err(_) => return format!("a Invalid amount '{}'\n", parts[2]),
            };
            lload_comm(ctx, &mut all_units[ci], item, amount, unload, &mut out).await
        };
        if ok {
            nunits += 1;
        }
    }
    if nunits == 0 {
        out.push_str("1 No units affected\n");
    } else {
        out.push_str(&format!(
            "1 {nunits} unit{} {}loaded\n",
            if nunits == 1 { "" } else { "s" },
            if unload { "un" } else { "" }
        ));
    }
    out.push_str(&format!("0 {cmd}\n"));
    out
}

/// ref: move_amount() in load.c
fn move_amount(sect_amt: i32, sect_max: i32, unit_amt: i32, unit_max: i32, loading: bool, amount: i32) -> i32 {
    let mut m = if amount < 0 { -amount - unit_amt } else if loading { amount } else { -amount };
    m = m.clamp(-unit_amt, unit_max - unit_amt);
    m.clamp(sect_amt - sect_max, sect_amt)
}

/// ref: load_comm_land()
async fn lload_comm(
    ctx: &CmdCtx<'_>,
    u: &mut LandUnit,
    item: Item,
    amount: i32,
    unload: bool,
    out: &mut String,
) -> bool {
    let Some(lchr) = LandChr::for_type(u.land_type as usize) else { return false };
    if u.ship >= 0 || u.carried_by_land >= 0 {
        out.push_str(&format!("1 {} is loaded on something; unload it first\n", lname(u)));
        return false;
    }
    let Ok(Some(mut sect)) = sectors::get_at(ctx.db, u.x, u.y).await else { return false };
    let xy = ctx.format_xy(u.x, u.y);
    let unit_amt = u.items.get(item) as i32;
    let sect_amt = sect.items.get(item) as i32;
    let m = move_amount(sect_amt, sect.item_max() as i32, unit_amt, lchr.cargo_cap(item) as i32, !unload, amount);
    // ref: load_comm_ok()
    if m == 0 {
        if lchr.cargo_cap(item) == 0 {
            out.push_str(&format!("1 {} can't carry {}\n", lname(u), item.name()));
        }
        return false;
    }
    if m > 0 && sect.own != ctx.cnum && !ctx.is_deity {
        out.push_str(&format!("1 Sector {xy} is not yours.\n"));
        return false;
    }
    if item == Item::Civil && sect.old_own != u.own {
        out.push_str(&format!("1 Civilians refuse to {} at {xy}!\n", if m < 0 { "disembark" } else { "board" }));
        return false;
    }
    sect.items.set(item, (sect_amt - m) as i16);
    u.items.set(item, (unit_amt + m) as i16);
    if item == Item::Milit && m > 0 {
        u.harden = 0;
    }
    if let Err(e) = land_units::put(ctx.db, u).await {
        out.push_str(&format!("1 {}: save error: {e}\n", lname(u)));
        return false;
    }
    let _ = sectors::put(ctx.db, &sect).await;
    if m > 0 {
        out.push_str(&format!("1 {m} {} loaded onto {} at {xy}\n", item.name(), lname(u)));
    } else {
        out.push_str(&format!("1 {} {} unloaded from {} at {xy}\n", -m, item.name(), lname(u)));
    }
    true
}

/// ref: load_land_land()
async fn lload_land(
    ctx: &CmdCtx<'_>,
    all: &mut [LandUnit],
    ci: usize,
    spec: &str,
    unload: bool,
    out: &mut String,
) -> bool {
    let carrier = all[ci].clone();
    let Some(cchr) = LandChr::for_type(carrier.land_type as usize) else { return false };
    if cchr.nland == 0 {
        out.push_str(&format!("1 {} cannot carry land units!\n", lname(&carrier)));
        return false;
    }
    let room = cchr.nland as usize;
    let mut aboard = all.iter().filter(|u| u.own != 0 && u.carried_by_land == carrier.uid).count();
    if !unload && aboard >= room {
        out.push_str(&format!("1 {} doesn't have room for any more land units!\n", lname(&carrier)));
        return false;
    }
    let xy = ctx.format_xy(carrier.x, carrier.y);
    let mut loaded = false;
    for i in 0..all.len() {
        let u = &all[i];
        if u.own == 0 || (u.own != ctx.cnum && !ctx.is_deity) || !land_spec_matches(spec, u) {
            continue;
        }
        if unload {
            if u.carried_by_land != carrier.uid || u.ship >= 0 {
                continue;
            }
        } else {
            if u.uid == carrier.uid {
                if spec.parse::<i32>().is_ok() {
                    out.push_str(&format!("1 {} can't be loaded onto itself!\n", lname(u)));
                }
                continue;
            }
            if u.x != carrier.x || u.y != carrier.y {
                continue;
            }
            if !land_loadable(u, all, out) {
                continue;
            }
            if aboard >= room {
                out.push_str(&format!("1 {} doesn't have room for any more land units!\n", lname(&carrier)));
                break;
            }
        }
        let u = &mut all[i];
        if unload {
            u.carried_by_land = -1;
        } else {
            u.carried_by_land = carrier.uid;
            u.harden = 0;
            aboard += 1;
        }
        u.x = carrier.x;
        u.y = carrier.y;
        if let Err(e) = land_units::put(ctx.db, u).await {
            out.push_str(&format!("1 {}: save error: {e}\n", lname(u)));
            continue;
        }
        out.push_str(&format!(
            "1 {} {} {} at {xy}.\n",
            lname(u),
            if unload { "unloaded from" } else { "loaded onto" },
            lname(&carrier)
        ));
        loaded = true;
    }
    loaded
}

/// ref: load_plane_land(), put_plane_on_land()
async fn lload_plane(
    ctx: &CmdCtx<'_>,
    carrier: &LandUnit,
    spec: &str,
    unload: bool,
    out: &mut String,
) -> bool {
    let Some(cchr) = LandChr::for_type(carrier.land_type as usize) else { return false };
    if cchr.nxlight == 0 {
        out.push_str(&format!("1 {} cannot carry extra-light planes.\n", lname(carrier)));
        return false;
    }
    let Ok(all_planes) = planes::get_all(ctx.db).await else { return false };
    let room = cchr.nxlight as usize;
    let mut aboard = all_planes.iter().filter(|p| p.own != 0 && p.land == carrier.uid).count();
    if !unload && aboard >= room {
        out.push_str(&format!("1 {} doesn't have room for any more extra-light planes\n", lname(carrier)));
        return false;
    }
    let xy = ctx.format_xy(carrier.x, carrier.y);
    let mut loaded = false;
    for p in &all_planes {
        if p.own == 0 || (p.own != ctx.cnum && !ctx.is_deity) || !plane_spec_matches(spec, p) {
            continue;
        }
        let Some(pchr) = PlaneChr::for_type(p.plane_type as usize) else { continue };
        if !pchr.flags.contains(PlaneChrFlags::XLIGHT) {
            out.push_str(&format!("1 Plane #{}: you can only load xlight planes onto units.\n", p.uid));
            continue;
        }
        let mut p = p.clone();
        if unload {
            if p.land != carrier.uid {
                continue;
            }
            p.land = -1;
        } else {
            if p.x != carrier.x || p.y != carrier.y {
                continue;
            }
            // ref: plane_loadable()
            if p.ship >= 0 {
                out.push_str(&format!("1 Plane #{} is already on ship #{}!\n", p.uid, p.ship));
                continue;
            }
            if p.land >= 0 {
                out.push_str(&format!("1 Plane #{} is already on land unit #{}!\n", p.uid, p.land));
                continue;
            }
            if p.harden > 0 {
                out.push_str(&format!("1 Plane #{} has been hardened and can't be loaded\n", p.uid));
                continue;
            }
            if aboard >= room {
                out.push_str(&format!("1 Can't put plane {} on this unit!\n", p.uid));
                continue;
            }
            p.land = carrier.uid;
            aboard += 1;
        }
        p.x = carrier.x;
        p.y = carrier.y;
        if planes::put(ctx.db, &p).await.is_err() {
            continue;
        }
        out.push_str(&format!(
            "1 {} #{} {} {} at {xy}.\n",
            pchr.name,
            p.uid,
            if unload { "unloaded from" } else { "loaded onto" },
            lname(carrier)
        ));
        loaded = true;
    }
    loaded
}
