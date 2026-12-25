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
// Ported from: src/server/xdump.c, src/lib/commands/xdump.c

// xdump command — dump game state in machine-readable form, for clients and
// tools.
// Usage: xdump <type> [area] [?cond ...]
//
// A deity sees every record.  A player sees only what is certainly visible
// to them: their own, in their own coordinates, without the fields 4.4.1
// keeps for deities.  ref: xdvisible() in src/lib/commands/xdump.c

use super::ctx::CmdCtx;
use empire_types::nation::NatStatus;
use empire_types::selector::{parse_scan_spec, Condition, ObjectType, SelectArea};
use empire_db::{scan, xdump};
use empire_db::scan::{MatchField, ScanResult};
use empire_db::xdump::Access;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let input = if args.is_empty() { "sect *" } else { args };

    let mut spec = match parse_scan_spec(input) {
        Ok(s) => s,
        Err(e) => return format!("a {e}\n"),
    };
    let access = if ctx.is_deity { Access::Deity } else { Access::Player };

    // Conditions are checked below, on what the player may see.  Checked
    // during the scan, "?x=40" would give away true coordinates.
    let conditions = std::mem::take(&mut spec.conditions);
    if !ctx.is_deity {
        if ctx.nat.status != NatStatus::Active {
            return format!("a Access to table {} denied\n", spec.object_type.xdump_name());
        }
        // A sector's number is its true position.
        if spec.object_type == ObjectType::Sector && matches!(spec.area, SelectArea::Uid(_)) {
            return "a Sectors can't be selected by number; use xdump sect * ?x=<x> ?y=<y>\n".to_string();
        }
    }
    if let Some(c) = conditions.iter().find(|c| xdump::hidden(spec.object_type, &c.field, access)) {
        return format!("a Condition on '{}' is not allowed\n", c.field);
    }

    let result = match scan::scan(ctx.db, &spec).await {
        Ok(r) => r,
        Err(e) => return format!("a database error: {e}\n"),
    };

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    // Keep the player's own records and show them in the player's coordinates.
    macro_rules! visible {
        ($v:expr, $own:ident, $($x:ident, $y:ident);+) => {{
            let mut v = $v;
            if !ctx.is_deity {
                v.retain(|r| r.$own == ctx.cnum);
                for r in &mut v {
                    $( r.$x = ctx.x_rel(r.$x); r.$y = ctx.y_rel(r.$y); )+
                }
            }
            select(v, &conditions)
        }};
    }
    let dump = match result {
        ScanResult::Nations(v)   => xdump::dump_nations(&visible!(v, cnum, xcap, ycap), ts, access),
        ScanResult::Sectors(v)   => xdump::dump_sectors(&visible!(v, own, x, y), ts, access),
        ScanResult::Ships(v)     => xdump::dump_ships(&visible!(v, own, x, y), ts, access),
        ScanResult::Planes(v)    => xdump::dump_planes(&visible!(v, own, x, y), ts, access),
        ScanResult::LandUnits(v) => xdump::dump_land_units(&visible!(v, own, x, y), ts, access),
        ScanResult::Nukes(v)     => xdump::dump_nukes(&visible!(v, own, x, y), ts, access),
    };

    let mut out = String::new();
    for line in dump.lines() {
        out.push_str(&format!("2 {line}\n"));
    }
    out.push_str("0 xdump\n");
    out
}

fn select<T: MatchField>(mut v: Vec<T>, conditions: &[Condition]) -> Vec<T> {
    v.retain(|r| r.matches_spec(conditions));
    v
}
