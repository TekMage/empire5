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
// Ported from: src/lib/commands/add.c

// "add" command — create or reset a nation slot.
// Usage: add <cnum|?> <name> <representative> <status>
//   status: v=visitor, p=player, g=god, d=delete
// Deity only.

use empire_db::nations;
use empire_types::nation::{Nation, NatFlags, NatStatus};
use crate::subs::nat_util::{name_problem, random_passwd};
use super::ctx::CmdCtx;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    if !ctx.is_deity {
        return "a Permission denied: deity only\n".to_string();
    }

    let parts: Vec<&str> = args.splitn(4, ' ').collect();
    if parts.len() < 4 {
        return "a Usage: add <cnum|?> <name> <representative> <v|p|g|d>\n".to_string();
    }

    let cnum_str     = parts[0].trim();
    let name_str     = parts[1].trim();
    let rep_str      = parts[2].trim();
    let status_char  = parts[3].trim().chars().next().unwrap_or(' ');

    // Validate name and representative lengths
    for name in [name_str, rep_str] {
        if let Some(problem) = name_problem(name) {
            return format!("a {name}: {problem}\n");
        }
    }

    // Parse target status
    let new_status = match status_char {
        'v' | 'V' => NatStatus::Visitor,
        'p' | 'P' => NatStatus::Active,
        'g' | 'G' => NatStatus::Deity,
        'd' | 'D' => NatStatus::Unused,
        _ => return format!("a Unknown status char '{}'; use v/p/g/d\n", status_char),
    };

    // Resolve target cnum
    let target_cnum: u8 = if cnum_str == "?" {
        // Find first unused slot (1..=99)
        let all = match nations::get_all(ctx.db).await {
            Ok(v) => v,
            Err(e) => return format!("a Database error: {e}\n"),
        };
        let used: std::collections::HashSet<u8> = all.iter().map(|n| n.cnum).collect();
        match (1u8..=99).find(|c| !used.contains(c)) {
            Some(c) => c,
            None => return "a No free country slots available\n".to_string(),
        }
    } else {
        match cnum_str.parse::<u8>() {
            Ok(c) => c,
            Err(_) => return format!("a Invalid country number '{}'\n", cnum_str),
        }
    };

    // Validate: cannot add or modify country 0 (deity slot)
    if target_cnum == 0 {
        return "a Cannot modify country 0\n".to_string();
    }
    if target_cnum > 99 {
        return format!("a Country number {} out of range (1-99)\n", target_cnum);
    }

    // Load existing nation or build a blank one
    let existing = match nations::get_by_cnum(ctx.db, target_cnum).await {
        Ok(opt) => opt,
        Err(e) => return format!("a Database error: {e}\n"),
    };

    // Players log in by name, so two countries can't share one.
    match nations::natbyname(ctx.db, name_str).await {
        Ok(Some(n)) if n.cnum != target_cnum =>
            return format!("a Country #{} is already called '{}'\n", n.cnum, name_str),
        Ok(_) => {}
        Err(e) => return format!("a Database error: {e}\n"),
    }

    let start_cash = ctx.config.game.start_cash;

    let mut nat = existing.unwrap_or_else(|| Nation {
        uid: target_cnum as i32,
        cnum: target_cnum,
        status: NatStatus::Unused,
        flags: NatFlags::empty(),
        name: String::new(),
        representative: String::new(),
        host_addr: String::new(),
        user_id: String::new(),
        xcap: 0, ycap: 0, xorg: 0, yorg: 0,
        money: 0, reserve: 0,
        tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
        login_count: 0, tele_cnt: 0, ann_cnt: 0, last_ann_read: 0,
        passwd_hash: String::new(),
        last_login: 0, last_logout: 0, news_time: 0,
        btu: ctx.config.game.max_btus, btu_tick: 0, timeused: 0,
    });

    // Reset the nation fields
    nat.status       = new_status;
    nat.name         = name_str.to_string();
    nat.representative = rep_str.to_string();
    nat.flags        = NatFlags::empty();
    nat.money        = if new_status == NatStatus::Unused { 0 } else { start_cash };
    nat.tech         = 0.0;
    nat.research     = 0.0;
    nat.education    = 0.0;
    nat.happiness    = 0.0;
    nat.reserve      = 0;
    nat.xcap         = 0;
    nat.ycap         = 0;
    nat.xorg         = 0;
    nat.yorg         = 0;

    if let Err(e) = nations::put(ctx.db, &nat).await {
        return format!("a Database error saving nation: {e}\n");
    }

    // The slot's old password goes with its old player.
    if let Err(e) = nations::clear_passwd(ctx.db, target_cnum).await {
        return format!("a Database error clearing the password: {e}\n");
    }
    let needs_password = matches!(new_status, NatStatus::Active | NatStatus::Deity)
        && !ctx.config.server.allow_no_password;
    let mut password_line = String::new();
    if needs_password {
        let password = random_passwd();
        if let Err(e) = nations::set_passwd(ctx.db, target_cnum, &password).await {
            return format!("a Database error setting the password: {e}\n");
        }
        password_line = format!("1 Password: {password}  (not shown again; the player can use 'change password')\n");
    }

    let action = if new_status == NatStatus::Unused { "deleted" } else { "created" };
    format!("1 Country {target_cnum}, {name_str}, {action}.\n{password_line}0 add\n")
}
