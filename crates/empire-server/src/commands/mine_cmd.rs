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
// Ported from: src/lib/commands/mine.c

// "mine"  <ships> <number>  — minelayers drop shells as sea mines.
// "lmine" <units> <number>  — engineers lay land mines in their own sector.

use empire_db::{land_units, sectors, ships};
use empire_types::commodity::Item;
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::sector::SectorType;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use super::ctx::CmdCtx;
use rand::rngs::StdRng;
use rand::SeedableRng;

use crate::subs::lndsub::land_spec_matches;
use crate::subs::supply::lnd_supply;
use crate::subs::shpsub::{ship_spec_matches, MINES_MAX};

/// ref: c_mine()
pub async fn run_mine(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: mine <ships> <number of mines>\n".to_string();
    }
    let mines: i32 = match parts[1].parse() {
        Ok(n) if n > 0 => n,
        _ => return "a Drop how many mines from each ship? (a positive number)\n".to_string(),
    };
    let all = match ships::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let mut out = String::new();
    for mut ship in all.into_iter().filter(|s| s.own == ctx.cnum && ship_spec_matches(parts[0], s)) {
        let Some(mchr) = ShipChr::for_type(ship.ship_type as usize) else { continue };
        if !mchr.flags.contains(ShipChrFlags::MINE_LAYER) {
            continue;
        }
        let shells = ship.items.get(Item::Shell) as i32;
        if shells == 0 {
            continue;
        }
        let avail = shells.min(mines);
        let mut sect = match sectors::get_at(ctx.db, ship.x, ship.y).await {
            Ok(Some(s)) if s.sector_type == SectorType::Sea => s,
            _ => {
                out.push_str("1 You can't lay mines there!!\n");
                continue;
            }
        };
        sect.mines = (sect.mines as i32 + avail).min(MINES_MAX) as i16;
        ship.items.set(Item::Shell, (shells - avail) as i16);
        ship.mission = 0;
        let _ = sectors::put(ctx.db, &sect).await;
        let _ = ships::put(ctx.db, &ship).await;
        out.push_str(&format!("1 Laying {avail} mines from {} #{}\n", mchr.name, ship.uid));
    }
    if out.is_empty() {
        out.push_str("1 No minelayers with shells match that.\n");
    }
    out.push_str("0 mine\n");
    out
}

/// ref: c_lmine()
pub async fn run_lmine(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: lmine <units> <number of mines>\n".to_string();
    }
    let wanted: i32 = match parts[1].parse() {
        Ok(n) if n >= 0 => n,
        _ => return "a Drop how many mines? (a number)\n".to_string(),
    };
    let all = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let mut out = String::new();
    for mut u in all.into_iter().filter(|u| u.own == ctx.cnum && land_spec_matches(parts[0], u)) {
        let Some(lchr) = LandChr::for_type(u.land_type as usize) else { continue };
        if !lchr.flags.contains(LandChrFlags::ENGINEER) {
            continue;
        }
        let name = format!("{} #{}", lchr.name, u.uid);
        if u.ship >= 0 || u.carried_by_land >= 0 {
            out.push_str(&format!(
                "1 {name} is on a {}\n",
                if u.ship >= 0 { "ship" } else { "land unit" }
            ));
            continue;
        }
        if u.mobil < 1 {
            out.push_str(&format!("1 {name} is out of mobility\n"));
            continue;
        }
        let mut sect = match sectors::get_at(ctx.db, u.x, u.y).await {
            Ok(Some(s)) if s.sector_type != SectorType::Sea
                && s.sector_type != SectorType::BridgeSpan
                && s.own == u.own => s,
            _ => {
                out.push_str("1 You can't lay mines there!!\n");
                continue;
            }
        };
        let xy = ctx.format_xy(sect.x, sect.y);
        if sect.own == sect.old_own {
            out.push_str(&format!("1 There are currently {} mines in {xy}\n", sect.mines));
        }
        if wanted == 0 {
            continue;
        }
        // Each mine costs a shell and a point of mobility.
        let todo = wanted.min(u.mobil as i32);
        // Draw shells from the supply network first.  ref: c_lmine()
        let mut rng = StdRng::from_entropy();
        lnd_supply(ctx, &mut u, Item::Shell, todo, &mut rng).await;
        if let Ok(Some(s)) = sectors::get_at(ctx.db, sect.x, sect.y).await {
            sect = s;
        }
        let laid = todo.min(u.items.get(Item::Shell) as i32);
        u.items.add(Item::Shell, -(laid as i16));
        u.mobil -= laid as i8;
        u.mission = 0;
        sect.mines = (sect.mines as i32 + laid).min(MINES_MAX) as i16;
        let _ = land_units::put(ctx.db, &u).await;
        let _ = sectors::put(ctx.db, &sect).await;
        if laid == wanted {
            out.push_str(&format!(
                "1 {name} laid a total of {laid} mines in {xy}{}\n",
                if u.items.get(Item::Shell) == 0 { " but is now out of shells" } else { "" }
            ));
        } else {
            out.push_str(&format!(
                "1 {name} ran out of {} before it could finish the job\n\
                 1 Only {laid} mines were laid in {xy}\n",
                if u.mobil > 0 { "shells" } else { "mobility" }
            ));
        }
    }
    if out.is_empty() {
        out.push_str("1 No engineers match that.\n");
    }
    out.push_str("0 lmine\n");
    out
}
