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
// Ported from: src/lib/commands/scut.c, scra.c

// "scuttle" command — destroy a ship, plane, or land unit outright, no
// location or efficiency requirement.  'scrap' (scrap_cmd.rs) runs through
// here too: it needs the right sector and gives back building materials.
//
// Usage: scuttle s <ship-spec> [force]
//        scuttle p <plane-spec>
//        scuttle l <land-spec> [force]
//
// Unlike 4.4.1, nothing aboard is lost unless the player says so.  On your
// own land goods, planes and units go ashore and are listed.  Anywhere
// else, or when the goods don't fit, the command refuses and lists what
// would be lost; 'force' goes ahead anyway.
//
// Land units currently aboard a ship can't be scuttled (matches
// 4.4.1 -- disembark with 'unload' first).
//
// v1 gap: 4.4.1 pays real cash for scuttling a trade ship (M_TRADE),
// scaled by distance sailed from its origin port -- that's the actual
// trade-ship profit mechanic, distinct from the opt_MARKET trading
// block. This version doesn't have the trade-distance economy ported
// (rate constants, etc.) yet, so scuttling a trade ship here just
// destroys it for nothing, same as any other ship.

use empire_db::{land_units, planes, sectors, ships, DbResult};
use empire_types::commodity::{Inventory, Item};
use empire_types::coords::Coord;
use empire_types::land_chr::LandChr;
use empire_types::plane_chr::PlaneChr;
use empire_types::sector::{Sector, SectorType};
use empire_types::ship_chr::ShipChr;

use super::ctx::CmdCtx;
use crate::subs::ashore::Aboard;
use crate::subs::lndsub::land_spec_matches;
use crate::subs::plnsub::plane_spec_matches;
use crate::subs::shpsub::ship_spec_matches;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum How {
    Scuttle,
    Scrap,
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    run_as(How::Scuttle, args, ctx).await
}

pub(super) async fn run_as(how: How, args: &str, ctx: &CmdCtx<'_>) -> String {
    let cmd = if how == How::Scrap { "scrap" } else { "scuttle" };
    let parts: Vec<&str> = args.split_whitespace().collect();
    let (kind, spec, force) = match parts[..] {
        [kind, spec] => (kind, spec, false),
        [kind, spec, f] if f.eq_ignore_ascii_case("force") => (kind, spec, true),
        _ => return format!("a Usage: {cmd} <s|p|l> <spec> [force]\n"),
    };
    let mut job = Job { how, force, ctx, out: String::new(), done: 0, refused: false };
    let (res, what) = match kind.chars().next() {
        Some('s') => (job.ships(spec).await, "ships"),
        Some('p') => (job.planes(spec).await, "planes"),
        Some('l') => (job.lands(spec).await, "land units"),
        _ => return "a Ships, land units, or planes only! (s, l, p)\n".to_string(),
    };
    let mut out = job.out;
    if let Err(e) = res {
        out.push_str(&format!("a DB error: {e}\n"));
        return out;
    }
    if job.done == 0 {
        out.push_str(&format!("1 No matching {what} {}.\n", how.past()));
    }
    if job.refused {
        // Starting with "Usage" makes it free (btu::is_usage): being asked
        // to confirm costs nothing, unless something else was broken up.
        let intro = if job.done == 0 { "Usage" } else { "To lose what is aboard" };
        out.push_str(&format!("1 {intro}: {cmd} {kind} {spec} force\n"));
    }
    out.push_str(&format!("0 {cmd}\n"));
    out
}

impl How {
    fn past(self) -> &'static str {
        if self == How::Scrap { "scrapped" } else { "scuttled" }
    }
}

/// 2/3 of build cost recovered, scaled by current efficiency -- ported
/// from scra.c's `mvec[i] * 2 / 3 * eff` (float math, truncated on
/// assignment back into an integer sector item count).
fn recovered(build_cost: i32, effic: i8) -> i16 {
    ((build_cost as f64) * (2.0 / 3.0) * (effic as f64 / 100.0)) as i16
}

/// The ship, plane or land unit being broken up.
struct Wreck {
    name: String,
    own: u8,
    x: Coord,
    y: Coord,
    effic: i8,
    lcm: i32,
    hcm: i32,
}

struct Job<'a, 'c> {
    how: How,
    force: bool,
    ctx: &'a CmdCtx<'c>,
    out: String,
    done: u32,
    refused: bool,
}

impl Job<'_, '_> {
    fn say(&mut self, line: &str) {
        self.out.push_str(&format!("1 {line}\n"));
    }

    fn mine(&self, own: u8) -> bool {
        own != 0 && (own == self.ctx.cnum || self.ctx.is_deity)
    }

    // Each record is read again when its turn comes: breaking up the one
    // before may have put it ashore.

    async fn ships(&mut self, spec: &str) -> DbResult<()> {
        let db = self.ctx.db;
        for s in ships::get_all(db).await? {
            if !self.mine(s.own) || !ship_spec_matches(spec, &s) { continue; }
            let Some(mut s) = ships::get(db, s.uid).await?.filter(|s| s.own != 0) else { continue };
            let Some(chr) = ShipChr::for_type(s.ship_type as usize) else { continue };
            let wreck = Wreck { name: format!("{} #{}", chr.name, s.uid), own: s.own,
                                x: s.x, y: s.y, effic: s.effic, lcm: chr.lcm, hcm: chr.hcm };
            let aboard = Aboard::ship(db, &s).await?;
            if self.break_up(&wreck, aboard, Some(SectorType::Harbor)).await? {
                (s.effic, s.items) = (0, Inventory::zero());
                ships::put(db, &s).await?;
            }
        }
        Ok(())
    }

    async fn planes(&mut self, spec: &str) -> DbResult<()> {
        let db = self.ctx.db;
        for p in planes::get_all(db).await? {
            if !self.mine(p.own) || !plane_spec_matches(spec, &p) { continue; }
            let Some(chr) = PlaneChr::for_type(p.plane_type as usize) else { continue };
            let wreck = Wreck { name: format!("{} #{}", chr.name, p.uid), own: p.own,
                                x: p.x, y: p.y, effic: p.effic, lcm: chr.lcm, hcm: chr.hcm };
            if self.break_up(&wreck, Aboard::nothing(), Some(SectorType::Airfield)).await? {
                // Under PLANE_MINEFF it is gone.  ref: pln_prewrite()
                planes::delete(db, p.uid).await?;
            }
        }
        Ok(())
    }

    async fn lands(&mut self, spec: &str) -> DbResult<()> {
        let db = self.ctx.db;
        for u in land_units::get_all(db).await? {
            if !self.mine(u.own) || !land_spec_matches(spec, &u) { continue; }
            let Some(mut u) = land_units::get(db, u.uid).await?.filter(|u| u.own != 0) else { continue };
            let Some(chr) = LandChr::for_type(u.land_type as usize) else { continue };
            let wreck = Wreck { name: format!("{} #{}", chr.name, u.uid), own: u.own,
                                x: u.x, y: u.y, effic: u.effic, lcm: chr.lcm, hcm: chr.hcm };
            if self.how == How::Scuttle && u.ship >= 0 {
                self.say(&format!("{} is on a ship, and cannot be scuttled!", wreck.name));
                continue;
            }
            let aboard = Aboard::land(db, &u).await?;
            if self.break_up(&wreck, aboard, None).await? {
                (u.effic, u.items) = (0, Inventory::zero());
                (u.ship, u.carried_by_land) = (-1, -1);
                land_units::put(db, &u).await?;
            }
        }
        Ok(())
    }

    /// Clear out `wreck` and report.  False if it stays as it is: 'scrap'
    /// not in a sector of type `yard`, or something aboard would be lost.
    async fn break_up(&mut self, wreck: &Wreck, aboard: Aboard, yard: Option<SectorType>) -> DbResult<bool> {
        let db = self.ctx.db;
        let name = &wreck.name;
        let xy = self.ctx.format_xy(wreck.x, wreck.y);
        let sect = sectors::get_at(db, wreck.x, wreck.y).await?;
        let mut shore: Option<Sector> = match self.how {
            How::Scuttle => sect.filter(|s| s.own == wreck.own),
            How::Scrap => {
                let fit = sect.filter(|s| {
                    self.mine(s.own) && yard.is_none_or(|t| s.sector_type == t && s.effic >= 60)
                });
                if fit.is_none() {
                    self.say(&match yard {
                        Some(SectorType::Harbor) => format!("{name} is not in a friendly 60%+ efficient harbor"),
                        Some(_) => format!("{name} is not in a friendly 60%+ efficient airfield"),
                        None => format!("{name} is not in a friendly sector"),
                    });
                    return Ok(false);
                }
                fit
            }
        };

        let lost = match &shore {
            Some(s) => aboard.too_much_for(s),
            None => aboard.list(),
        };
        if !lost.is_empty() && !self.force {
            let why = if shore.is_some() { "has no room for all of it" } else { "is not your land" };
            self.say(&format!("{name} not {}: {xy} {why}. You would lose:", self.how.past()));
            self.say(&format!("  {lost}"));
            self.refused = true;
            return Ok(false);
        }

        self.say(&format!("{name} {} in {xy}", self.how.past()));
        self.done += 1;
        let Some(sect) = &mut shore else {
            if !aboard.is_empty() {
                let lost = aboard.lose(db, name).await?;
                self.say(&format!("  Lost with it: {lost}"));
            }
            return Ok(true);
        };
        let saved = aboard.put_ashore(db, sect).await?;
        if !saved.is_empty() {
            self.say(&format!("  Put ashore: {saved}"));
        }
        if !lost.is_empty() {
            self.say(&format!("  Lost, no room: {lost}"));
        }
        if self.how == How::Scrap {
            let max = sect.item_max();
            for (item, cost) in [(Item::Lcm, wreck.lcm), (Item::Hcm, wreck.hcm)] {
                let n = recovered(cost, wreck.effic);
                let over = sect.items.add_capped(item, n, max);
                if n > over {
                    self.say(&format!("  Recovered: {} {}", n - over, item.name()));
                }
                if over > 0 {
                    self.say(&format!("  No room for {over} recovered {}", item.name()));
                }
            }
        }
        sectors::put(db, sect).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::test_world::{TestWorld, BLUE, RED};

    #[test]
    fn recovered_scales_with_efficiency() {
        assert_eq!(recovered(60, 100), 40);
        assert_eq!(recovered(10, 100), 6); // 6.666.. truncates to 6
        assert_eq!(recovered(60, 50), 20);
        assert_eq!(recovered(60, 0), 0);
    }

    /// A laden carrier (#1) at x,y: 10 military, 50 food, plane #1, and
    /// unit #1, which has 5 guns and plane #2 aboard.
    async fn laden(w: &TestWorld, x: Coord, y: Coord) {
        w.ship(1, RED, x, y, "car", |s| s.items.set(Item::Food, 50)).await;
        w.plane(1, RED, x, y, "f1", |p| p.ship = 1).await;
        w.land(1, RED, x, y, "inf", |u| {
            u.ship = 1;
            u.items.set(Item::Gun, 5);
        }).await;
        w.plane(2, RED, x, y, "f1", |p| p.land = 1).await;
    }

    async fn plane_gone(w: &TestWorld, uid: i32) -> bool {
        planes::get(w.db(), uid).await.unwrap().is_none()
    }

    #[tokio::test]
    async fn harbor_saves_everything() {
        for cmd in ["scuttle", "scrap"] {
            let w = TestWorld::new(&format!("ashore-{cmd}")).await;
            w.own(RED, 2, 2, SectorType::Harbor).await;
            laden(&w, 2, 2).await;
            let out = w.cmd(RED, &format!("{cmd} s 1")).await;
            assert!(out.contains("Put ashore: ") && !out.contains("ost"), "{out}");
            for what in ["10 military", "50 food", "#1"] {
                assert!(out.contains(what), "{what}: {out}");
            }
            let s = w.at(2, 2).await;
            assert_eq!((s.items.get(Item::Milit), s.items.get(Item::Food)), (10, 50));
            assert_eq!(s.items.get(Item::Lcm) > 0, cmd == "scrap", "{out}");
            assert_eq!(w.vessel(1).await.own, 0);
            let u = w.unit(1).await;
            assert_eq!((u.own, u.ship, u.effic, u.items.get(Item::Gun)), (RED, -1, 100, 5));
            let (p, q) = (w.aircraft(1).await, w.aircraft(2).await);
            assert_eq!((p.own, p.ship, p.effic), (RED, -1, 100));
            assert_eq!((q.own, q.land, q.effic), (RED, 1, 100));
        }
    }

    #[tokio::test]
    async fn at_sea_only_with_force() {
        let w = TestWorld::new("ashore-sea").await;
        laden(&w, 20, 2).await;
        let out = w.cmd(RED, "scuttle s 1").await;
        assert!(out.contains("not scuttled") && out.contains("50 food"), "{out}");
        assert!(out.contains("scuttle s 1 force"), "{out}");
        assert!(crate::subs::btu::is_usage(&out), "a refusal is free: {out}");
        assert_eq!(w.vessel(1).await.own, RED);
        assert_eq!(w.unit(1).await.ship, 1);

        let out = w.cmd(RED, "scuttle s 1 force").await;
        assert!(out.contains("Lost with it: ") && out.contains("50 food"), "{out}");
        assert!(!crate::subs::btu::is_usage(&out), "{out}");
        assert_eq!((w.vessel(1).await.own, w.unit(1).await.own), (0, 0));
        assert!(plane_gone(&w, 1).await && plane_gone(&w, 2).await);
    }

    #[tokio::test]
    async fn an_empty_ship_needs_no_force() {
        let w = TestWorld::new("ashore-empty").await;
        w.ship(1, RED, 20, 2, "car", |s| s.items = Inventory::zero()).await;
        let out = w.cmd(RED, "scuttle s 1").await;
        assert!(out.contains("#1 scuttled in -12,2"), "{out}");
        assert_eq!(w.vessel(1).await.own, 0);
    }

    #[tokio::test]
    async fn a_full_harbor_refuses() {
        for cmd in ["scuttle", "scrap"] {
            let w = TestWorld::new(&format!("ashore-full-{cmd}")).await;
            w.own(RED, 2, 2, SectorType::Harbor).await;
            let max = w.at(2, 2).await.item_max();
            w.sect(2, 2, |s| s.items.set(Item::Food, max - 20)).await;
            laden(&w, 2, 2).await;
            let out = w.cmd(RED, &format!("{cmd} s 1")).await;
            assert!(out.contains("no room for all of it") && out.contains("  30 food\n"), "{out}");
            assert_eq!((w.vessel(1).await.own, w.unit(1).await.ship), (RED, 1));
            assert_eq!(w.at(2, 2).await.items.get(Item::Milit), 0);

            let out = w.cmd(RED, &format!("{cmd} s 1 force")).await;
            assert!(out.contains("20 food") && out.contains("Lost, no room: 30 food"), "{out}");
            assert_eq!(w.at(2, 2).await.items.get(Item::Food), max);
            assert_eq!((w.vessel(1).await.own, w.unit(1).await.ship), (0, -1));
        }
    }

    #[tokio::test]
    async fn several_at_once() {
        let w = TestWorld::new("ashore-many").await;
        w.own(RED, 2, 2, SectorType::Harbor).await;
        w.ship(1, RED, 2, 2, "car", |_| ()).await;
        w.ship(2, RED, 2, 2, "car", |_| ()).await;
        w.ship(3, RED, 20, 2, "car", |_| ()).await;
        w.ship(4, BLUE, 2, 2, "car", |_| ()).await;
        let out = w.cmd(RED, "scuttle s *").await;
        assert_eq!(w.at(2, 2).await.items.get(Item::Milit), 20, "{out}");
        assert!(out.contains("#3 not scuttled") && out.contains("scuttle s * force"), "{out}");
        assert!(!crate::subs::btu::is_usage(&out), "two were scuttled: {out}");
        let mut own = Vec::new();
        for uid in 1..=4 { own.push(w.vessel(uid).await.own); }
        assert_eq!(own, [0, 0, RED, BLUE]);
    }

    #[tokio::test]
    async fn land_units_and_what_rides_on_them() {
        let w = TestWorld::new("ashore-land").await;
        w.own(RED, 2, 2, SectorType::Agri).await;
        w.own(BLUE, 4, 2, SectorType::Agri).await;
        for (uid, x) in [(1, 2), (3, 4)] {
            w.land(uid, RED, x, 2, "inf", |u| u.items.set(Item::Milit, 30)).await;
            w.land(uid + 1, RED, x, 2, "inf", |u| u.carried_by_land = uid).await;
            w.plane(uid, RED, x, 2, "f1", |p| p.land = uid).await;
        }
        let out = w.cmd(RED, "scuttle l 1").await;
        assert!(out.contains("Put ashore: 30 military"), "{out}");
        assert_eq!((w.unit(1).await.own, w.unit(2).await.own), (0, RED));
        assert_eq!((w.unit(2).await.carried_by_land, w.aircraft(1).await.land), (-1, -1));

        let out = w.cmd(RED, "scuttle l 3").await;
        assert!(out.contains("not your land"), "{out}");
        assert_eq!(w.unit(3).await.own, RED);
        w.cmd(RED, "scuttle l 3 force").await;
        assert_eq!((w.unit(3).await.own, w.unit(4).await.own), (0, 0));
        assert!(plane_gone(&w, 3).await);
        assert_eq!(w.at(4, 2).await.items.get(Item::Milit), 0, "nothing for Blue");
    }

    #[tokio::test]
    async fn a_scrapped_plane_is_gone() {
        let w = TestWorld::new("ashore-plane").await;
        w.own(RED, 2, 2, SectorType::Airfield).await;
        w.plane(1, RED, 2, 2, "f1", |_| ()).await;
        w.plane(2, RED, 20, 2, "f1", |_| ()).await;
        let out = w.cmd(RED, "scrap p 1-2").await;
        assert!(out.contains("Recovered: ") && out.contains("#2 is not in a friendly"), "{out}");
        assert!(plane_gone(&w, 1).await && !plane_gone(&w, 2).await);
        w.cmd(RED, "scuttle p 2").await;
        assert!(plane_gone(&w, 2).await);
    }

    #[tokio::test]
    async fn only_force_may_follow() {
        let w = TestWorld::new("ashore-usage").await;
        w.ship(1, RED, 20, 2, "car", |_| ()).await;
        for line in ["scuttle s", "scuttle s 1 please", "scrap s 1 force now"] {
            let out = w.cmd(RED, line).await;
            assert!(out.starts_with("a Usage"), "{line}: {out}");
        }
        assert_eq!(w.vessel(1).await.own, RED);
    }
}
