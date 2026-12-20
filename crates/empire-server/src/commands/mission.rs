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
// Ported from: src/lib/commands/miss.c, src/lib/subs/mission.c
// Known contributors to the original:
//    Steve McClure, 1996-2000
//    Markus Armbruster, 2003-2021

// "mission" / "miss" command — set standing orders for ships, planes, or land units.
//
// Usage: mission UNIT-TYPE UNIT-SPEC MISSION-TYPE [OP-SECT] [RADIUS]
//
// OP-SECT: the centre of the mission area (4.4.1's op sector); each
//   unit's own sector if left off.
//
// UNIT-TYPE: 's' = ship, 'p' = plane, 'l' = land unit
// UNIT-SPEC: "*" for all owned, single uid, or comma-separated uids.
// MISSION-TYPE: letter code:
//   o = off (no mission)
//   i = intercept
//   s = support (allied attack support)
//   e = escort
//   r = reserve (react to attack)
//   a = air defense
//   p = pindown (suppress enemy planes)
//   b = besiege (siege a sector)
//   f = oil ferry (Empire 5): OP-SECT is the harbor, RADIUS the oil
//       platform's uid; see update/oilops.rs
// RADIUS: optional reaction radius in sectors (default: max range of unit).

use empire_db::{ships, planes, land_units, sectors};
use empire_types::sector::SectorType;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use super::ctx::CmdCtx;

/// Mission type codes — match C's M_* constants in include/mission.h.
#[allow(dead_code)]
mod mission_code {
    pub const OFF:       i16 = 0;
    pub const INTERCEPT: i16 = 1;
    pub const SUPPORT:   i16 = 2;
    pub const ESCORT:    i16 = 3;
    pub const RESERVE:   i16 = 4;
    pub const AIR_DEF:   i16 = 5;
    pub const PINDOWN:   i16 = 6;
    pub const BESIEGE:   i16 = 7;
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 3 {
        return "a Usage: mission UNIT-TYPE UNIT-SPEC MISSION-TYPE [OP-SECT] [RADIUS]\n".to_string();
    }

    let unit_type = parts[0].to_lowercase();
    let unit_spec = parts[1];
    let mission_char = parts[2].chars().next().unwrap_or('o');
    // Optional op sector, then optional radius.  ref: mission.c
    let mut rest = parts[3..].iter().copied();
    let mut next = rest.next();
    let op: Option<(i16, i16)> = match next {
        Some(a) if a.contains(',') => {
            let Some((rx, ry)) = super::sector_sel::parse_rel_xy(a) else {
                return format!("a Bad op sector '{a}'\n");
            };
            next = rest.next();
            Some((ctx.x_abs(rx), ctx.y_abs(ry)))
        }
        _ => None,
    };
    let radius: i16 = match next {
        Some(r) => match r.parse() {
            Ok(v) => v,
            Err(_) => return format!("a Bad radius '{r}'\n"),
        },
        None => i16::MAX,
    };

    let mission_code = match parse_mission(mission_char) {
        Some(m) => m,
        None => return format!(
            "a Unknown mission type '{}'. Use o/i/s/e/r/a/p/b/f.\n",
            mission_char
        ),
    };

    let mission_name = mission_name(mission_code);

    // Oil ferry: 'mission s <ships> f <harbor> <platform>'.  The harbor
    // goes in the op sector, the platform's uid in the radius.
    if mission_code == crate::update::oilops::MI_FERRY {
        if !matches!(unit_type.as_str(), "s" | "ship") {
            return "a Only ships can ferry oil.\n".to_string();
        }
        let Some((hx, hy)) = op else {
            return "a Usage: mission s <ships> f <harbor> <platform-uid>\n".to_string();
        };
        if radius == i16::MAX {
            return "a Usage: mission s <ships> f <harbor> <platform-uid>\n".to_string();
        }
        match sectors::get_at(ctx.db, hx, hy).await {
            Ok(Some(h)) if h.sector_type == SectorType::Harbor && (h.own == ctx.cnum || ctx.is_deity) => {}
            _ => return format!("a {} is not one of your harbors.\n", ctx.format_xy(hx, hy)),
        }
        let is_platform = ships::get_all(ctx.db).await.unwrap_or_default().iter().any(|p| {
            p.uid == radius as i32
                && (p.own == ctx.cnum || ctx.is_deity)
                && ShipChr::for_type(p.ship_type as usize)
                    .is_some_and(|c| c.flags.contains(ShipChrFlags::PLATFORM))
        });
        if !is_platform {
            return format!("a Ship #{radius} is not one of your oil platforms.\n");
        }
    }

    let mut out = String::new();
    let mut count = 0u32;

    match unit_type.as_str() {
        "s" | "ship" => {
            let all = match ships::get_all(ctx.db).await {
                Ok(v) => v,
                Err(e) => return format!("a DB error: {e}\n"),
            };
            for mut ship in all {
                if ship.own != ctx.cnum && !ctx.is_deity { continue; }
                if !crate::subs::shpsub::ship_spec_matches(unit_spec, &ship) { continue; }
                ship.mission = mission_code;
                ship.mission_radius = radius;
                (ship.opx, ship.opy) = op.unwrap_or((ship.x, ship.y));
                if let Err(e) = ships::put(ctx.db, &ship).await {
                    out.push_str(&format!("1 Ship #{}: save error: {e}\n", ship.uid));
                } else {
                    count += 1;
                }
            }
        }
        "p" | "plane" => {
            let all = match planes::get_all(ctx.db).await {
                Ok(v) => v,
                Err(e) => return format!("a DB error: {e}\n"),
            };
            for mut plane in all {
                if plane.own != ctx.cnum && !ctx.is_deity { continue; }
                if !crate::subs::plnsub::plane_spec_matches(unit_spec, &plane) { continue; }
                plane.mission = mission_code;
                plane.mission_radius = radius;
                (plane.opx, plane.opy) = op.unwrap_or((plane.x, plane.y));
                if let Err(e) = planes::put(ctx.db, &plane).await {
                    out.push_str(&format!("1 Plane #{}: save error: {e}\n", plane.uid));
                } else {
                    count += 1;
                }
            }
        }
        "l" | "land" => {
            let all = match land_units::get_all(ctx.db).await {
                Ok(v) => v,
                Err(e) => return format!("a DB error: {e}\n"),
            };
            for mut unit in all {
                if unit.own != ctx.cnum && !ctx.is_deity { continue; }
                if !crate::subs::lndsub::land_spec_matches(unit_spec, &unit) { continue; }
                unit.mission = mission_code;
                unit.mission_radius = radius;
                (unit.opx, unit.opy) = op.unwrap_or((unit.x, unit.y));
                if let Err(e) = land_units::put(ctx.db, &unit).await {
                    out.push_str(&format!("1 Land unit #{}: save error: {e}\n", unit.uid));
                } else {
                    count += 1;
                }
            }
        }
        other => {
            return format!(
                "a Unknown unit type '{other}'. Use s(ship), p(lane), l(and).\n"
            );
        }
    }

    if count == 0 {
        out.push_str("1 No matching units found.\n");
    } else {
        let radius_str = if mission_code == crate::update::oilops::MI_FERRY {
            format!("platform #{radius}")
        } else if radius == i16::MAX {
            "max".to_string()
        } else {
            radius.to_string()
        };
        out.push_str(&format!(
            "1 Set mission '{mission_name}' for {count} unit(s) (radius: {radius_str})\n"
        ));
    }

    out.push_str("0 mission\n");
    out
}

fn parse_mission(c: char) -> Option<i16> {
    match c.to_ascii_lowercase() {
        'o' => Some(mission_code::OFF),
        'i' => Some(mission_code::INTERCEPT),
        's' => Some(mission_code::SUPPORT),
        'e' => Some(mission_code::ESCORT),
        'r' => Some(mission_code::RESERVE),
        'a' => Some(mission_code::AIR_DEF),
        'p' => Some(mission_code::PINDOWN),
        'b' => Some(mission_code::BESIEGE),
        'f' => Some(crate::update::oilops::MI_FERRY),
        _   => None,
    }
}

fn mission_name(code: i16) -> &'static str {
    match code {
        mission_code::OFF       => "off",
        mission_code::INTERCEPT => "intercept",
        mission_code::SUPPORT   => "support",
        mission_code::ESCORT    => "escort",
        mission_code::RESERVE   => "reserve",
        mission_code::AIR_DEF   => "air defense",
        mission_code::PINDOWN   => "pindown",
        mission_code::BESIEGE   => "besiege",
        crate::update::oilops::MI_FERRY => "oil ferry",
        _                       => "unknown",
    }
}

