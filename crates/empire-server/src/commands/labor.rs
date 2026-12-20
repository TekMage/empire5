// Empire - A multi-player, client/server Internet based war game.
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
// Empire 5 addition.  Replaces 4.4.1's 'convert' (conquered civilians
// forced into uncompensated workers), which Empire 5 never had.

// "labor" command — hire and release utility workers (uw).
//
// Usage:
//   labor                                   where your workers are, and
//                                           what they cost an update
//   labor hire <number>                     hire workers at your capital
//   labor release <sects> <number>          let workers go from sectors
//   labor release ship <ships> <number>     ... or from ships
//
// Utility workers are hired labor: they work at full rate wherever you
// put them, but they don't pay tax, don't have children, and cost a wage
// every update ([rates] money_uw, paid in update::prepare_sects and
// pay_unit_workers).  You hire them only at your capital, so getting them
// where they're needed is up to you ('move', 'load').  Released workers
// leave the game; they don't become civilians.
//
// <number> for release: up to that many per sector or ship; negative
// keeps that many and releases the rest, as with 'demobilize'.

use empire_db::{land_units, sectors, ships};
use empire_types::commodity::Item;
use empire_types::sector_chr::SectorChr;

use super::ctx::CmdCtx;
use super::sector_sel::SectSpec;
use crate::subs::shpsub::ship_spec_matches;

const USAGE: &str = "a Usage: labor [hire <number> | release <sects> <number> | release ship <ships> <number>]\n";

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    match parts.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => summary(ctx).await,
        Some("hire" | "h") => match parts.get(1).and_then(|n| n.parse::<i32>().ok()) {
            Some(n) if n > 0 => hire(ctx, n).await,
            _ => USAGE.to_string(),
        },
        Some("release" | "r") => match (parts.get(1).copied(), parts.len()) {
            (Some("s" | "ship" | "ships"), 4) => match parts[3].parse::<i32>() {
                Ok(n) if n != 0 => release_ships(ctx, parts[2], n).await,
                _ => USAGE.to_string(),
            },
            (Some(spec), 3) => match parts[2].parse::<i32>() {
                Ok(n) if n != 0 => release_sectors(ctx, spec, n).await,
                _ => USAGE.to_string(),
            },
            _ => USAGE.to_string(),
        },
        _ => USAGE.to_string(),
    }
}

/// A worker's wage for one update.
fn wage_per_update(ctx: &CmdCtx<'_>) -> f64 {
    -ctx.config.rates.money_uw * ctx.etu as f64
}

/// How many to release from `have`: up to `n`, or all but `-n`.
fn release_count(have: i16, n: i32) -> i16 {
    if have <= 0 {
        return 0;
    }
    if n < 0 {
        (have as i32 - (-n).min(have as i32)) as i16
    } else {
        n.min(have as i32) as i16
    }
}

async fn summary(ctx: &CmdCtx<'_>) -> String {
    let mut out = String::new();
    let mut total: i64 = 0;
    for s in sectors::get_all(ctx.db).await.unwrap_or_default() {
        let uw = s.items.get(Item::Uw);
        if s.own == ctx.cnum && uw > 0 {
            out.push_str(&format!("1 {:>9}  {:<12} {uw:>5} uw\n",
                ctx.format_xy(s.x, s.y), SectorChr::for_type(s.sector_type).name));
            total += uw as i64;
        }
    }
    for s in ships::get_all(ctx.db).await.unwrap_or_default() {
        let uw = s.items.get(Item::Uw);
        if s.own == ctx.cnum && uw > 0 {
            out.push_str(&format!("1 {:>9}  ship #{:<6} {uw:>5} uw\n", ctx.format_xy(s.x, s.y), s.uid));
            total += uw as i64;
        }
    }
    for l in land_units::get_all(ctx.db).await.unwrap_or_default() {
        let uw = l.items.get(Item::Uw);
        if l.own == ctx.cnum && uw > 0 {
            out.push_str(&format!("1 {:>9}  unit #{:<6} {uw:>5} uw\n", ctx.format_xy(l.x, l.y), l.uid));
            total += uw as i64;
        }
    }
    let wage = wage_per_update(ctx);
    if total == 0 {
        out.push_str("1 You have no utility workers.\n");
    }
    out.push_str(&format!(
        "1 {total} utility workers, ${:.0} in wages an update (${wage:.2} each)\n",
        total as f64 * wage
    ));
    out.push_str("0 labor\n");
    out
}

async fn hire(ctx: &CmdCtx<'_>, n: i32) -> String {
    let (cx, cy) = (ctx.nat.xcap, ctx.nat.ycap);
    let mut cap = match sectors::get_at(ctx.db, cx, cy).await {
        Ok(Some(s)) if s.own == ctx.cnum => s,
        _ => return "a You have no capital to hire workers at.\n".to_string(),
    };
    let xy = ctx.format_xy(cx, cy);
    let have = cap.items.get(Item::Uw) as i32;
    let room = (SectorChr::for_type(cap.sector_type).maxpop.min(cap.item_max() as i32) - have).max(0);
    if room == 0 {
        return format!("a Your capital {xy} has no room for more workers; move some out first.\n");
    }
    let mut n = n.min(room);

    // Don't hire more than one update's wages can cover.
    let wage = wage_per_update(ctx);
    if wage > 0.0 {
        let affordable = (ctx.nat.money as f64 / wage).floor().max(0.0) as i32;
        if affordable == 0 {
            return "a You can't afford to pay even one worker's wage.\n".to_string();
        }
        n = n.min(affordable);
    }

    cap.items.set(Item::Uw, (have + n) as i16);
    if let Err(e) = sectors::put(ctx.db, &cap).await {
        return format!("a database error: {e}\n");
    }
    let mut out = format!("1 {n} utility workers hired at {xy} ({} there now)\n", have + n);
    out.push_str(&format!(
        "1 They cost ${:.0} an update in wages until you release them\n",
        n as f64 * wage
    ));
    out.push_str("0 labor\n");
    out
}

async fn release_sectors(ctx: &CmdCtx<'_>, spec: &str, n: i32) -> String {
    let filter = match SectSpec::parse(spec, ctx).await {
        Ok(f) => f,
        Err(e) => return format!("a {e}\n"),
    };
    let mut out = String::new();
    let mut total = 0i64;
    for mut s in sectors::get_all(ctx.db).await.unwrap_or_default() {
        if s.own != ctx.cnum || !filter.matches(&s, ctx.world_x, ctx.world_y) {
            continue;
        }
        let have = s.items.get(Item::Uw);
        let k = release_count(have, n);
        if k <= 0 {
            continue;
        }
        s.items.set(Item::Uw, have - k);
        if let Err(e) = sectors::put(ctx.db, &s).await {
            out.push_str(&format!("1 database error: {e}\n"));
            continue;
        }
        out.push_str(&format!("1 {k} released in {} ({} left)\n", ctx.format_xy(s.x, s.y), have - k));
        total += k as i64;
    }
    finish_release(ctx, out, total)
}

async fn release_ships(ctx: &CmdCtx<'_>, spec: &str, n: i32) -> String {
    let mut out = String::new();
    let mut total = 0i64;
    for mut s in ships::get_all(ctx.db).await.unwrap_or_default() {
        if s.own != ctx.cnum || !ship_spec_matches(spec, &s) {
            continue;
        }
        let have = s.items.get(Item::Uw);
        let k = release_count(have, n);
        if k <= 0 {
            continue;
        }
        s.items.set(Item::Uw, have - k);
        if let Err(e) = ships::put(ctx.db, &s).await {
            out.push_str(&format!("1 database error: {e}\n"));
            continue;
        }
        out.push_str(&format!("1 {k} released from ship #{} ({} left)\n", s.uid, have - k));
        total += k as i64;
    }
    finish_release(ctx, out, total)
}

fn finish_release(ctx: &CmdCtx<'_>, mut out: String, total: i64) -> String {
    if total == 0 {
        out.push_str("1 No utility workers released.\n");
    } else {
        out.push_str(&format!(
            "1 {total} utility workers released; ${:.0} less in wages an update\n",
            total as f64 * wage_per_update(ctx)
        ));
    }
    out.push_str("0 labor\n");
    out
}

#[cfg(test)]
mod tests {
    use super::release_count;

    #[test]
    fn release_counts() {
        assert_eq!(release_count(100, 30), 30);
        assert_eq!(release_count(100, 300), 100);
        assert_eq!(release_count(100, -30), 70, "keep 30");
        assert_eq!(release_count(100, -300), 0, "keep more than there are");
        assert_eq!(release_count(0, 30), 0);
    }
}
