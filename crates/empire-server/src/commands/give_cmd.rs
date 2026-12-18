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
// Ported from: src/lib/commands/give.c and report_divine_gift() in
// src/lib/subs/actofgod.c

// "give" — deity puts commodities into sectors, or takes them out.
//
// give <COMM> <SECTS> <NUM>
//
// A positive NUM adds, a negative NUM takes away; a sector never goes
// below 0 or above what it can hold.  The owner gets a telegram.

use empire_db::{nations, sectors, telegrams};
use empire_types::commodity::Item;
use empire_types::sector::Sector;

use super::ctx::CmdCtx;
use super::move_cmd::item_from_str;
use super::sector_sel::SectSpec;
use crate::subs::geo;

const USAGE: &str = "a Usage: give <COMM> <SECTS> <NUM>\n";

/// The new amount after giving `amt` to a sector holding `have` of at
/// most `max`.  ref: c_give()
pub fn after_gift(have: i32, amt: i32, max: i32) -> i32 {
    if amt < 0 && have + amt < 0 {
        0
    } else if amt > 0 && have > max - amt {
        max
    } else {
        have + amt
    }
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    if !ctx.is_deity {
        return "a Permission denied: deity only\n".to_string();
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 3 {
        return USAGE.to_string();
    }
    let Some(item) = item_from_str(&parts[0].to_lowercase()) else {
        return USAGE.to_string();
    };
    let amt: i32 = match parts[2].parse() {
        Ok(n) if n != 0 => n,
        _ => return USAGE.to_string(),
    };
    let spec = match SectSpec::parse(parts[1], ctx).await {
        Ok(s) => s,
        Err(e) => return format!("a {e}\n"),
    };
    let all = match sectors::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };

    let mut out = String::new();
    for mut sect in all.into_iter().filter(|s| spec.matches(s, ctx.world_x, ctx.world_y)) {
        let n = sect.items.get(item) as i32;
        let m = after_gift(n, amt, sect.item_max() as i32);
        sect.items.set(item, m as i16);
        if let Err(e) = sectors::put(ctx.db, &sect).await {
            out.push_str(&format!("a DB error: {e}\n"));
            return out;
        }
        report_divine_gift(ctx, &sect, item, m - n).await;
        let here = ctx.format_xy(sect.x, sect.y);
        if m - n != amt {
            out.push_str(&format!(
                "1 Only {} {} in {here}\n",
                (m - n).abs(), if m - n >= 0 { "given" } else { "taken" },
            ));
        }
        out.push_str(&format!("1 {m} {} in {here}\n", item.name()));
    }
    out
}

/// Tell the owner what the deity gave or took.  ref: report_divine_gift()
async fn report_divine_gift(ctx: &CmdCtx<'_>, sect: &Sector, item: Item, amt: i32) {
    let whom = sect.own;
    if whom == 0 || whom == ctx.cnum || amt == 0 {
        return;
    }
    let owner = match nations::get_by_cnum(ctx.db, whom).await {
        Ok(Some(n)) => n,
        other => {
            tracing::warn!(whom, ?other, "give: owner not found");
            return;
        }
    };
    let place = geo::format_xy(&owner, sect.x, sect.y, ctx.world_x, ctx.world_y);
    let msg = if amt > 0 {
        format!("{} gave you {amt} {} in {place}\n", ctx.nat.name, item.name())
    } else {
        format!("{} stole {} {} from {place}\n", ctx.nat.name, -amt, item.name())
    };
    if let Err(e) = telegrams::send(ctx.db, whom, ctx.cnum, telegrams::TEL_BULLETIN, &msg).await {
        tracing::warn!(whom, error = %e, "give: bulletin not sent");
    }
}

#[cfg(test)]
mod tests {
    use super::after_gift;

    #[test]
    fn gift_adds_and_takes() {
        assert_eq!(after_gift(100, 250, 9999), 350);
        assert_eq!(after_gift(100, -40, 9999), 60);
    }

    #[test]
    fn gift_stays_in_bounds() {
        assert_eq!(after_gift(100, -500, 9999), 0);
        assert_eq!(after_gift(9900, 500, 9999), 9999);
    }
}
