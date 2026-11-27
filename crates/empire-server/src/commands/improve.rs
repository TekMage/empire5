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
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.
//
// Ported from: src/lib/commands/improve.c
// Known contributors to the original:
//    Steve McClure, 1996-2000
//    Markus Armbruster, 2004-2016

// "improve" command — raise a sector's road, rail or defence rating.
//
// Usage: improve <road|rail|defense> SECT-SPEC [AMOUNT]
//   AMOUNT is the number of percentage points to buy; omit it to improve as
//   far as the sector's mobility, materials and the nation's money allow.
//   (The reference prompts for the amount sector by sector; this server is
//   non-interactive, so an omitted amount means "as much as possible".)
//
// What a percentage point costs comes from the infrastructure table (see
// empire_types::infra): materials in LCM and HCM, sector mobility, and dollars.
// The reference asks for no engineer — mobility, materials and money are the
// only constraints, so a sector with nothing stored cannot be improved.

use empire_db::{nations, sectors};
use empire_types::commodity::Item;
use empire_types::infra::Infra;
use empire_types::item_chr::ItemChr;
use super::ctx::CmdCtx;
use super::sector_sel::SectSpec;
use crate::update::round_avg;

/// The two materials an infrastructure kind can consume, with the amount
/// needed for 100%.  infra.config only ever fills in LCM and HCM.
fn materials(lcm: i16, hcm: i16) -> [(Item, i16); 2] {
    [(Item::Lcm, lcm), (Item::Hcm, hcm)]
}

/// What one sector can afford, and why not if it can't improve at all.
struct Outcome {
    /// Percentage points affordable (0 means: skip this sector).
    points: i32,
    /// Shortages to report, in the order the reference reports them.
    shortages: Vec<Shortage>,
    /// True when the nation has run out of money: later sectors cannot be
    /// paid for either, so the sector loop stops.  ref: improve.c's `break`.
    stop: bool,
}

/// A resource that ran out.  Formatted into a message by the caller, which
/// knows how to render coordinates.
enum Shortage {
    Mobility,
    Material(Item),
}

/// How many percentage points one sector can actually be improved by.
///
/// This is improve.c's cascade of caps, kept free of I/O so it can be tested:
/// headroom to 100%, then the amount asked for, then mobility (which must not
/// be spent below one point), then each material held in the sector, and
/// finally what the nation's remaining wallet covers.  Each cap only ever
/// lowers the answer, so a sector short on one thing still gets what it can
/// afford from the others.
fn plan_improve(
    wanted: Option<i32>,
    current: i32,
    mobil: i32,
    held: (i32, i32),
    money_left: f64,
    chr: &empire_types::infra::InfraChr,
) -> Outcome {
    let mut shortages = Vec::new();

    let mut maxup = 100 - current;
    if let Some(w) = wanted {
        if w < maxup {
            maxup = w;
        }
    }
    // Already at 100%, or nothing asked for: the reference moves on without a
    // word, before it looks at what the sector could afford.
    if maxup == 0 {
        return Outcome { points: 0, shortages: Vec::new(), stop: false };
    }

    // Mobility: leave one point behind, as the reference does.  Too little
    // mobility abandons this sector outright, without checking materials.
    let lim = (mobil - 1) * 100 / chr.bmobil as i32;
    if lim <= 0 {
        return Outcome { points: 0, shortages: vec![Shortage::Mobility], stop: false };
    }
    if maxup > lim {
        maxup = lim;
    }

    // Materials stored in the sector, against what 100% would need.
    for (item, need, got) in [
        (Item::Lcm, chr.lcm as i32, held.0),
        (Item::Hcm, chr.hcm as i32, held.1),
    ] {
        if need == 0 {
            continue;
        }
        let lim = got * 100 / need;
        if lim <= 0 {
            shortages.push(Shortage::Material(item));
        }
        if maxup > lim {
            maxup = lim;
        }
    }

    if maxup <= 0 {
        return Outcome { points: 0, shortages, stop: false };
    }

    let lim = (money_left * 100.0 / chr.cost as f64).floor() as i32;
    if lim <= 0 {
        return Outcome { points: maxup, shortages, stop: true };
    }
    if maxup > lim {
        maxup = lim;
    }

    Outcome { points: maxup, shortages, stop: false }
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return "10 Usage: improve <road|rail|defense> SECT-SPEC [AMOUNT]\n".to_string();
    }

    // The reference matches a two-letter prefix: ro/ad, ra/il, de/fense.
    let kind = parts[0].to_ascii_lowercase();
    let infra = if kind.starts_with("ro") {
        Infra::Road
    } else if kind.starts_with("ra") {
        Infra::Rail
    } else if kind.starts_with("de") {
        Infra::Defense
    } else {
        return "10 Improve what ('road', 'rail' or 'defense')?\n".to_string();
    };

    let chr = infra.chr();
    if !chr.enabled {
        return format!("10 {} improvement is disabled.\n", chr.name);
    }

    let Some(&spec_str) = parts.get(1) else {
        return "10 Usage: improve <road|rail|defense> SECT-SPEC [AMOUNT]\n".to_string();
    };

    // Percentage points to buy; None means "as much as the sector can afford".
    let wanted: Option<i32> = match parts.get(2) {
        None => None,
        Some(s) => match s.parse::<i32>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return format!("10 Invalid amount '{s}'\n"),
        },
    };

    let filter = match SectSpec::parse(spec_str, ctx).await {
        Ok(f) => f,
        Err(e) => return format!("10 {e}\n"),
    };
    let all_sectors = match sectors::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("10 database error: {e}\n"),
    };

    let mut out = String::new();
    let mut improved = 0u32;
    let mut nat = ctx.nat.clone();
    // The reference banks the bill in player->dolcost and settles it at the
    // update; this server has no deferred billing, so it accumulates and
    // settles once at the end.
    let mut bill = 0.0f64;

    for mut sect in all_sectors.into_iter() {
        if sect.own == 0 || (sect.own != ctx.cnum && !ctx.is_deity) {
            continue;
        }
        if !filter.matches(&sect, ctx.world_x, ctx.world_y) {
            continue;
        }

        let xy = ctx.format_xy(sect.x, sect.y);
        let value = sect.infra(infra) as i32;

        let maxup = if ctx.is_deity {
            // Deities improve freely: the reference has no exemption, but this
            // server lets administrators skip cost checks, as `build` does.
            let headroom = 100 - value;
            match wanted {
                Some(w) => w.min(headroom),
                None => headroom,
            }
        } else {
            let plan = plan_improve(
                wanted,
                value,
                sect.mobil as i32,
                (sect.items.get(Item::Lcm) as i32, sect.items.get(Item::Hcm) as i32),
                nat.money as f64 - bill,
                chr,
            );

            for shortage in plan.shortages {
                match shortage {
                    Shortage::Mobility => {
                        out.push_str(&format!("1 Not enough mobility in {xy}\n"));
                    }
                    Shortage::Material(item) => out.push_str(&format!(
                        "1 Not enough {} in {xy}\n",
                        ItemChr::for_item(item).name,
                    )),
                }
            }
            if plan.stop {
                out.push_str(&format!(
                    "1 Not enough money left to improve {xy} by {}%\n",
                    plan.points,
                ));
                break; // wallet empty; later sectors cannot be paid for either
            }
            plan.points
        };

        if maxup <= 0 {
            continue;
        }

        // Pay: materials and mobility from the sector, dollars from the nation.
        if !ctx.is_deity {
            for (item, per_100) in materials(chr.lcm, chr.hcm) {
                if per_100 == 0 {
                    continue;
                }
                let used = round_avg(maxup as f64 * per_100 as f64 / 100.0);
                sect.items.set(item, sect.items.get(item) - used as i16);
            }
            sect.mobil -= round_avg(maxup as f64 * chr.bmobil as f64 / 100.0) as i8;
            bill += maxup as f64 * chr.cost as f64 / 100.0;
        }

        let newval = (value + maxup).min(100);
        sect.set_infra(infra, newval as u8);
        out.push_str(&format!(
            "1 Sector {xy} {} increased from {value}% to {newval}%\n",
            chr.name,
        ));

        if let Err(e) = sectors::put(ctx.db, &sect).await {
            out.push_str(&format!("1 {xy}: sector save error: {e}\n"));
            continue;
        }
        improved += 1;
    }

    if improved == 0 {
        out.push_str(&format!("10 {}: No sector(s)\n", parts[0]));
        return out;
    }

    if !ctx.is_deity && bill > 0.0 {
        nat.money -= bill.round() as i32;
        if let Err(e) = nations::put(ctx.db, &nat).await {
            out.push_str(&format!("1 nation save error: {e}\n"));
        }
    }

    out.push_str(&format!("1 {improved} sector{}\n", if improved == 1 { "" } else { "s" }));
    out.push_str("0 improve\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped road network: 200 LCM, 200 HCM, 100 mobility, $200 per 100%.
    fn road() -> &'static empire_types::infra::InfraChr {
        Infra::Road.chr()
    }

    /// Plenty of everything: the only limit is the headroom to 100%.
    #[test]
    fn unlimited_resources_reach_the_headroom() {
        let o = plan_improve(None, 0, 101, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 100);
        assert!(!o.stop);
        assert!(o.shortages.is_empty());

        let o = plan_improve(None, 60, 101, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 40);
    }

    #[test]
    fn asking_for_less_is_asking_for_less() {
        let o = plan_improve(Some(30), 0, 101, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 30);
    }

    #[test]
    fn a_sector_at_100_percent_is_skipped_silently() {
        let o = plan_improve(None, 100, 101, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 0);
        assert!(o.shortages.is_empty(), "the reference says nothing here");
    }

    #[test]
    fn mobility_caps_the_improvement_and_keeps_one_point() {
        // 100 mobility buys 99 points: one point must stay behind.
        let o = plan_improve(None, 0, 100, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 99);

        // 50 mobility buys 49.
        let o = plan_improve(None, 0, 50, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 49);
    }

    #[test]
    fn no_mobility_reports_and_skips() {
        let o = plan_improve(None, 0, 1, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 0);
        assert!(matches!(o.shortages.as_slice(), [Shortage::Mobility]));

        let o = plan_improve(None, 0, 0, (10_000, 10_000), 1e6, road());
        assert_eq!(o.points, 0);
        assert!(matches!(o.shortages.as_slice(), [Shortage::Mobility]));
    }

    #[test]
    fn materials_cap_the_improvement() {
        // 200 LCM covers exactly 100%, but 100 HCM only covers half.
        let o = plan_improve(None, 0, 101, (200, 100), 1e6, road());
        assert_eq!(o.points, 50);
    }

    #[test]
    fn a_missing_material_is_named_and_stops_the_sector() {
        let o = plan_improve(None, 0, 101, (0, 10_000), 1e6, road());
        assert_eq!(o.points, 0);
        assert!(matches!(o.shortages.as_slice(), [Shortage::Material(Item::Lcm)]));

        // Both short: the reference complains about each one it checks.
        let o = plan_improve(None, 0, 101, (0, 0), 1e6, road());
        assert_eq!(o.shortages.len(), 2);
    }

    #[test]
    fn money_caps_the_improvement() {
        // $10,000 at $2 per point buys 500 points, more than the headroom.
        let o = plan_improve(None, 0, 101, (10_000, 10_000), 10_000.0, road());
        assert_eq!(o.points, 100);

        // $10 buys 5 points.
        let o = plan_improve(None, 0, 101, (10_000, 10_000), 10.0, road());
        assert_eq!(o.points, 5);
    }

    #[test]
    fn an_empty_wallet_stops_the_whole_command() {
        let o = plan_improve(None, 0, 101, (10_000, 10_000), 1.0, road());
        assert!(o.stop, "later sectors cannot be paid for either");

        let o = plan_improve(None, 0, 101, (10_000, 10_000), 0.0, road());
        assert!(o.stop);

        let o = plan_improve(None, 0, 101, (10_000, 10_000), -5.0, road());
        assert!(o.stop);
    }

    #[test]
    fn rails_cost_less_than_roads() {
        // Rail: 100 LCM, 100 HCM, $100 per 100% — half of road's price.
        let rail = Infra::Rail.chr();
        let by_road = plan_improve(None, 0, 101, (100, 100), 1e6, road());
        let by_rail = plan_improve(None, 0, 101, (100, 100), 1e6, rail);
        assert_eq!(by_road.points, 50, "100 of each material is half a road");
        assert_eq!(by_rail.points, 100, "the same stock completes a rail");
    }

    #[test]
    fn the_defence_factor_is_disabled() {
        // improve refuses it before looking at any sector.
        assert!(!Infra::Defense.enabled());
    }
}
