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
// Ported from: src/lib/common/hap_fact.c  (hap_fact, hap_req)
//              src/lib/update/populace.c  (populace)
//              src/lib/update/revolt.c    (revolt, guerrilla, take_casualties)
//              src/lib/update/land.c      (upd_land morale floor)

// Happiness and its consequences, run once per update before production:
//
//   populace()  — a nation below its happiness requirement (hap_req) slowly
//                 loses the loyalty of its civilians.  Disloyal sectors work
//                 less, report unrest and sometimes revolt.
//   revolt()    — turns some civilians and uw into guerrillas (che).
//   guerrilla() — che fight the sector's military, blow things up, recruit,
//                 move, and can hand the sector back to its old owner.
//
// Happiness also sets the floor land-unit morale recovers to
// (land_morale_floor) and scales the che a conquered sector raises
// (hap_fact, used by takeover).
//
// Sector loyalty in Empire counts DISloyalty: 0 is loyal, 127 rebellious.

use std::collections::HashMap;

use rand::Rng;

use empire_types::commodity::Item;
use empire_types::coords::{Coord, NatId};
use empire_types::land::LandUnit;
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::nation::{NatStatus, Nation};
use empire_types::plane::Plane;
use empire_types::sector::{Sector, CHE_MAX};
use empire_types::sector_chr::SectorChr;

use super::damage::{damage, item_damage};
use super::geo;
use super::takeover::{takeover_land_unit, takeover_plane, takeover_sector};

/// 4.4.1 econfig morale_base: land-unit morale floor before happiness.
pub const MORALE_BASE: i32 = 42;

/// Military each land unit type carries at 100% (land.config "mil"),
/// indexed like LandChr.  Casualties cost efficiency in proportion.
pub const LAND_MIL: [i32; 22] = [
    20, 25, 100, 100, 100, 100, 25, 990, 0, 0, 20,
    25, 25, 25, 25, 20, 20, 50, 100, 50, 50, 10,
];

const DIROFF6: [(Coord, Coord); 6] = [(1, -1), (2, 0), (1, 1), (-1, 1), (-2, 0), (-1, -1)];

// ── Levels ────────────────────────────────────────────────────────────────────

/// Happiness a nation needs to keep its citizens content.
pub fn hap_req(nat: &Nation) -> f64 {
    (nat.tech - 40.0) / 40.0 + nat.education / 3.0
}

/// Ratio of the target's happiness to the other side's, 0.8 ..= 2.0.
/// Happier people fight che better and raise fewer of them.
pub fn hap_fact(target_hap: f64, other_hap: f64) -> f64 {
    let f = if other_hap != 0.0 && target_hap != 0.0 {
        target_hap / other_hap
    } else if other_hap == 0.0 && target_hap == 0.0 {
        1.0
    } else if target_hap != 0.0 {
        2.0
    } else {
        0.8
    };
    f.clamp(0.8, 2.0)
}

/// Lowest morale (retreat %) a land unit recovers to each update.
pub fn land_morale_floor(nat_hap: f64) -> i16 {
    (MORALE_BASE - nat_hap as i32) as i16
}

// ── Shared state for one update pass ──────────────────────────────────────────

/// Nations by number, telegram lines and news collected during the pass.
pub struct RevoltCtx<'a> {
    nats: HashMap<NatId, &'a Nation>,
    world_x: i32,
    world_y: i32,
    /// Lines for each nation's "domestic report" telegram.
    pub msgs: Vec<(NatId, String)>,
    /// (actor, victim) pairs for N_FREEDOM_FIGHT news.
    pub news: Vec<(NatId, NatId)>,
}

impl<'a> RevoltCtx<'a> {
    pub fn new(nations: &'a [Nation], world_x: i32, world_y: i32) -> Self {
        RevoltCtx {
            nats: nations.iter().map(|n| (n.cnum, n)).collect(),
            world_x, world_y,
            msgs: Vec::new(),
            news: Vec::new(),
        }
    }

    fn hap(&self, cnum: NatId) -> f64 {
        self.nats.get(&cnum).map_or(0.0, |n| n.happiness)
    }

    /// Sector coordinates as `cnum` sees them (ownxy / xyas).
    fn xy(&self, cnum: NatId, x: Coord, y: Coord) -> String {
        match self.nats.get(&cnum) {
            Some(n) => geo::format_xy(n, x, y, self.world_x, self.world_y),
            None => format!("{x},{y}"),
        }
    }

    fn wu(&mut self, to: NatId, msg: String) {
        if to != 0 { self.msgs.push((to, msg)); }
    }
}

// ── Random helpers (4.4.1 chance.c semantics) ─────────────────────────────────

fn chance(rng: &mut impl Rng, p: f64) -> bool { rng.gen::<f64>() < p }
/// 0 ..= n-1
fn roll0(rng: &mut impl Rng, n: i32) -> i32 { if n <= 0 { 0 } else { rng.gen_range(0..n) } }
/// 1 ..= n
fn roll(rng: &mut impl Rng, n: i32) -> i32 { 1 + roll0(rng, n) }
fn roundavg(rng: &mut impl Rng, v: f64) -> i32 {
    let f = v.floor();
    f as i32 + chance(rng, v - f) as i32
}

// ── populace.c ────────────────────────────────────────────────────────────────

/// Loyalty, work and unrest for one sector (4.4.1 populace()).
pub fn populace(s: &mut Sector, etu: i32, ctx: &mut RevoltCtx, rng: &mut impl Rng) {
    let civ = s.items.get(Item::Civil) as i32;
    let mil = s.items.get(Item::Milit) as i32;
    if civ == 0 && mil == 0 && s.items.get(Item::Uw) == 0 {
        return;
    }
    if s.own != s.old_own && s.loyal == 0 {
        s.old_own = s.own;
    }

    if let Some(nat) = ctx.nats.get(&s.own).copied() {
        let hap = nat.happiness;
        let req = hap_req(nat);
        if s.own != 0 && s.own == s.old_own && hap < req && chance(rng, (req - hap) / 5.0) {
            // Unhappy civilians: a 20% chance per point below hap_req.
            let n = roundavg(rng, etu as f64 * 0.125).max(1);
            s.loyal = (s.loyal as i32 + roll(rng, n)).min(127) as u8;
        }
    }

    if s.loyal > 65 && mil < civ / 20 {
        let work_red = s.loyal as i32 - (49 + roll(rng, 15));
        s.work = (s.work as i32 - work_red).max(0) as u8;
        if chance(rng, work_red as f64 / 1000.0) {
            // Small chance of rebellion: at most 6.7% a sector per update.
            revolt(s, rng);
        } else if chance(rng, 0.30) && s.own != 0 {
            let xy = ctx.xy(s.own, s.x, s.y);
            ctx.wu(s.own, format!("Civil unrest in {xy}!"));
        }
    }

    if s.loyal > 0 {
        let mut n = s.loyal as i32;
        if chance(rng, 0.75) {
            n -= roundavg(rng, etu as f64 * 0.25);
        } else {
            n += roundavg(rng, etu as f64 * 0.125);
        }
        s.loyal = n.clamp(0, 127) as u8;
        if s.loyal == 0 && s.old_own != s.own {
            let xy = ctx.xy(s.own, s.x, s.y);
            ctx.wu(s.own, format!("Sector {xy} is now fully yours"));
            s.old_own = s.own;
        }
    }
}

// ── revolt.c ──────────────────────────────────────────────────────────────────

/// Civilians and uw take up arms against the owner (4.4.1 revolt()).
pub fn revolt(s: &mut Sector, rng: &mut impl Rng) {
    let che_max = CHE_MAX as i32;
    let mut che = s.che as i32;
    if che != 0 && (s.che_target != s.own || che >= che_max) {
        return;
    }
    let civ = s.items.get(Item::Civil) as i32;
    let uw = s.items.get(Item::Uw) as i32;
    if che > (civ + uw) * 3 {
        return;
    }

    // che due to civilian unrest
    let n = 10 - roll0(rng, 20);
    let mut che_civ = 3 + civ * n / 500;
    if che_civ < 0 {
        che_civ = 0;
    } else if che_civ * 3 > civ {
        che_civ = civ / 3;
    }
    che_civ = che_civ.min(che_max - che);
    che += che_civ;

    // che due to uw unrest
    let mut che_uw = 0;
    if che < che_max {
        let n = 9 + roll(rng, 30);
        che_uw = (5 + uw * n / 500).min(uw).min(che_max - che);
        che += che_uw;
    }

    if che_civ + che_uw > 0 {
        s.che_target = s.own;
        s.che = che as u8;
        s.items.set(Item::Civil, (civ - che_civ) as i16);
        s.items.set(Item::Uw, (uw - che_uw) as i16);
    }
}

fn is_security(u: &LandUnit) -> bool {
    LandChr::for_type(u.land_type as usize)
        .is_some_and(|c| c.flags.contains(LandChrFlags::SECURITY))
}

fn prland(u: &LandUnit) -> String {
    let name = LandChr::for_type(u.land_type as usize).map_or("unit", |c| c.name);
    format!("{name} #{}", u.uid)
}

/// The owner's land units standing in sector `s` (not aboard anything).
fn units_in<'u>(s: &Sector, lands: &'u mut [LandUnit]) -> impl Iterator<Item = &'u mut LandUnit> {
    let (x, y, own) = (s.x, s.y, s.own);
    lands.iter_mut().filter(move |u| {
        u.x == x && u.y == y && u.own == own && u.effic > 0
            && u.ship < 0 && u.carried_by_land < 0
    })
}

/// Kill `mc` military: sector mil first, then land units (4.4.1
/// take_casualties).  Returns how many died.
fn take_casualties(s: &mut Sector, lands: &mut [LandUnit], mc: i32,
                   ctx: &mut RevoltCtx) -> i32 {
    let orig_mil = s.items.get(Item::Milit) as i32;
    if mc <= orig_mil {
        s.items.set(Item::Milit, (orig_mil - mc) as i16);
        return mc;
    }
    s.items.set(Item::Milit, 0);

    let nunits = units_in(s, lands).filter(|u| u.items.get(Item::Milit) > 0).count() as i32;
    if nunits == 0 {
        return orig_mil;
    }
    let mut taken = orig_mil;
    let each = (mc - taken) / nunits + 2;
    // Spread over units without wrecking any, security troops first;
    // then take what is still owed even if units die.
    for (each, security) in [(each, true), (each, false), (-1, false), (-1, true)] {
        taken += casualties_from_lands(s, lands, mc - taken, each, security, ctx);
    }
    taken
}

fn casualties_from_lands(s: &Sector, lands: &mut [LandUnit], cas: i32, each: i32,
                         security: bool, ctx: &mut RevoltCtx) -> i32 {
    let mut taken = 0;
    for u in units_in(s, lands) {
        if taken >= cas { break; }
        let mil = u.items.get(Item::Milit) as i32;
        if mil == 0 || is_security(u) != security { continue; }
        let full = LAND_MIL.get(u.land_type as usize).copied().unwrap_or(0).max(1);
        let eff_per_cas = 100.0 / full as f64;
        let mut cantake = mil;
        if each >= 0 {
            cantake = cantake.min(each)
                .min(((u.effic as f64 - 40.0) / eff_per_cas) as i32);
        }
        let deq = cantake.min(cas - taken);
        if deq <= 0 { continue; }
        taken += deq;
        u.effic = (u.effic as f64 - deq as f64 * eff_per_cas) as i8;
        u.mobil = (u.mobil as f64 - deq as f64 * eff_per_cas / 2.0).max(-127.0) as i8;
        u.items.set(Item::Milit, (mil - deq) as i16);
        if u.effic < empire_types::land::LAND_MIN_EFF {
            taken += u.items.get(Item::Milit) as i32;
            u.items.set(Item::Milit, 0);
            u.effic = 0;
            let xy = ctx.xy(u.own, u.x, u.y);
            ctx.wu(u.own, format!("{} dies fighting guerrillas in {xy}", prland(u)));
        }
    }
    taken
}

/// Guerrilla warfare in sector `idx` (4.4.1 guerrilla()).
///
/// * no military: the che subvert the population;
/// * che outnumber the military: shoot-out, and a win may retake the
///   sector for its old owner;
/// * outnumbered less than 5:1: terrorism disrupts work and damages things;
/// * outnumbered 5:1 or more: they slip away to a less-guarded sector.
pub fn guerrilla(
    idx: usize,
    sectors: &mut [Sector],
    coord_map: &HashMap<(Coord, Coord), usize>,
    lands: &mut [LandUnit],
    planes: &mut [Plane],
    ctx: &mut RevoltCtx,
    rng: &mut impl Rng,
) {
    if sectors[idx].che == 0 {
        return;
    }
    let che_max = CHE_MAX as i32;
    let (sx, sy) = (sectors[idx].x, sectors[idx].y);
    let victim = sectors[idx].own;
    let actor = sectors[idx].old_own;
    let mut che = sectors[idx].che as i32;
    let mut civ = sectors[idx].items.get(Item::Civil) as i32;
    let mut uw = sectors[idx].items.get(Item::Uw) as i32;
    let mut mil = sectors[idx].items.get(Item::Milit) as i32;
    let (mut mc, mut cc) = (0, 0);
    let (mut recruit, mut convert, mut mv) = (false, false, false);
    let mut security_bonus = 0.0;

    // Land-unit troops count as military; security units raid first.
    {
        let s = &sectors[idx];
        let fighting_target = s.che_target == s.own;
        let mut raids = Vec::new();
        for u in units_in(s, lands) {
            let umil = u.items.get(Item::Milit) as i32;
            mil += umil;
            if !fighting_target || !is_security(u) { continue; }
            security_bonus += 3.0 * umil as f64 * u.effic as f64 / 100.0;
            let r = umil * u.effic as i32 / 500;
            let kill = if r < 1 { 0 } else { roll(rng, r) }.min(che);
            if kill > 0 {
                che -= kill;
                raids.push((prland(u), kill));
            }
        }
        for (name, kill) in raids {
            let xy = ctx.xy(victim, sx, sy);
            ctx.wu(victim, format!("{name} kills {kill} guerrilla{} in raid at {xy}!",
                                   if kill == 1 { "" } else { "s" }));
        }
    }
    if che <= 0 {
        sectors[idx].che = 0;
        sectors[idx].che_target = 0;
        return;
    }

    let target = sectors[idx].che_target;
    let target_alive = target != 0 && ctx.nats.get(&target)
        .is_some_and(|n| n.status != NatStatus::Unused);
    if !target_alive {
        // Target nation is gone: the che retire.
        let s = &mut sectors[idx];
        s.che = 0;
        s.che_target = 0;
        s.items.set(Item::Civil, (civ + che).min(i16::MAX as i32) as i16);
        return;
    }
    let hf = hap_fact(ctx.hap(target), ctx.hap(sectors[idx].old_own));

    if sectors[idx].own != target {
        mv = true;
    } else {
        let ratio = (mil as f64 + security_bonus) / che as f64;
        let odds = che as f64 / (mil as f64 + security_bonus + che as f64) / hf;
        if mil == 0 {
            let xy = ctx.xy(victim, sx, sy);
            ctx.wu(victim, format!("Revolutionary subversion reported in {xy}!"));
            recruit = true;
            convert = true;
        } else if che > mil {
            // Shoot it out with the military.
            while che > cc && mil > mc {
                if chance(rng, odds) { mc += 1 } else { cc += 1 }
            }
            if mil > mc {
                // Military won.
                let s = &mut sectors[idx];
                s.loyal = (s.loyal as i32 - roll0(rng, 15)).max(0) as u8;
            } else {
                convert = true;
                recruit = true;
            }
            mc = take_casualties(&mut sectors[idx], lands, mc, ctx);
            che -= cc;
            mil -= mc;
        } else if ratio < 5.0 {
            // Terrorism: disrupts work and damages the sector.
            let n = (roll0(rng, 10) + roll0(rng, che)).min(100);
            let s = &mut sectors[idx];
            s.work = (s.work as i32 - n).max(0) as u8;
            let xy = ctx.xy(victim, sx, sy);
            ctx.wu(victim, format!("Production {} disrupted by terrorists in {xy}",
                                   effadv(n)));
            sect_damage(s, n / 10);
            civ = s.items.get(Item::Civil) as i32;
            uw = s.items.get(Item::Uw) as i32;
            mil = s.items.get(Item::Milit) as i32;
            recruit = true;
        } else {
            mv = true;
        }

        if mil > 0 && che > 0 && chance(rng, ratio * 0.10) {
            // The military catch them: 20% of the troops engage.
            let n = mil / 5 + 1;
            let odds = che as f64 / (n as f64 + security_bonus / 5.0 + che as f64) / hf;
            let (mut m2, mut c2) = (0, 0);
            while che > c2 && n > m2 {
                if chance(rng, odds) { m2 += 1 } else { c2 += 1 }
            }
            m2 = take_casualties(&mut sectors[idx], lands, m2, ctx);
            che -= c2;
            mil -= m2;
            mc += m2;
            cc += c2;
            recruit = false;
        }

        if convert && sectors[idx].loyal >= 50 {
            // Che won: the sector goes back to its old owner.
            let s = &mut sectors[idx];
            let oldmob = s.mobil;
            if s.own == s.old_own {
                s.old_own = 0;
            }
            let newown = s.old_own;
            let oldown = s.own;
            let hf_take = if newown == 0 { 1.0 } else { hap_fact(ctx.hap(newown), ctx.hap(oldown)) };
            for p in planes.iter_mut().filter(|p| p.x == sx && p.y == sy && p.own == oldown) {
                takeover_plane(p, newown, oldown);
            }
            for u in lands.iter_mut().filter(|u| u.x == sx && u.y == sy) {
                let spy = LandChr::for_type(u.land_type as usize)
                    .is_some_and(|c| c.flags.contains(LandChrFlags::SPY));
                let detect = 110 - u.effic as i32;
                let r = roll(rng, 100);
                takeover_land_unit(u, newown, oldown, r, spy, detect);
            }
            let rn = rng.gen_range(0..100);
            takeover_sector(s, newown, hf_take, rn);
            s.mobil = oldmob;
            civ = s.items.get(Item::Civil) as i32 + s.items.get(Item::Uw) as i32;
            uw = 0;
            let n = civ / 20;
            civ -= n;
            if civ > i16::MAX as i32 {
                uw = civ - i16::MAX as i32;
                civ = i16::MAX as i32;
            }
            s.items.set(Item::Civil, civ as i16);
            s.items.set(Item::Uw, uw as i16);
            s.items.set(Item::Milit, n as i16);
            mv = true;
            recruit = false;
            if s.own != 0 {
                let xy = ctx.xy(s.own, sx, sy);
                ctx.wu(s.own, format!("Sector {xy} has been retaken!"));
            }
        }

        if recruit && che > 0 {
            // Loyalty drops while the che recruit.
            let s = &mut sectors[idx];
            let mut n = s.loyal as i32;
            if n < 30 {
                n += roll(rng, 5);
            } else if n < 70 {
                n += roll(rng, 10) + 3;
            }
            s.loyal = n.min(127) as u8;
            if s.old_own != s.own || n > 100 {
                let mut k = (civ * roll0(rng, 3) / 200) as f64 / hf;
                k = k.min((che_max - che) as f64);
                let k = k as i32;
                che += k;
                civ -= k;
                s.items.set(Item::Civil, civ as i16);
            }
            let k = (uw * roll0(rng, 3) / 200).min(che_max - che);
            che += k;
            uw -= k;
            s.items.set(Item::Uw, uw as i16);
        }
    }

    // Move to the least-guarded neighbouring sector of the target.
    if mv && che > 0 {
        let mut min_mil = if convert { 999 } else { mil };
        let mut nicest = None;
        for (dx, dy) in DIROFF6 {
            let nx = (sx + dx).rem_euclid(ctx.world_x as Coord);
            let ny = (sy + dy).rem_euclid(ctx.world_y as Coord);
            let Some(&j) = coord_map.get(&(nx, ny)) else { continue };
            let n = &sectors[j];
            if SectorChr::for_type(n.sector_type).mob0 < 0.0 { continue; }
            if n.own != target { continue; }
            if n.che > 0 && (n.che_target != target || n.che as i32 + che > che_max) {
                continue;
            }
            // Che know troop strength only roughly.
            let mut val = (n.items.get(Item::Milit) as i32 + 5) / 10 * 10;
            val += roll(rng, 10) - 6;
            if val >= min_mil { continue; }
            nicest = Some(j);
            min_mil = val;
        }
        if let Some(j) = nicest {
            sectors[j].che = (sectors[j].che as i32 + che).min(che_max) as u8;
            sectors[j].che_target = target;
            che = 0;
        }
    }

    let s = &mut sectors[idx];
    if che > 0 {
        s.che = che.min(che_max) as u8;
        s.che_target = target;
    } else {
        s.che = 0;
        s.che_target = 0;
    }
    if mc > 0 || cc > 0 {
        let xy = ctx.xy(target, sx, sy);
        ctx.wu(target, format!("Guerrilla warfare in {xy}"));
        if s.own == target {
            ctx.wu(target, format!("  body count: troops: {mc}, rebels: {cc}"));
        } else {
            ctx.wu(target, format!("  rebels murder {mc} military"));
        }
        ctx.news.push((actor, victim));
    }
    if s.own != victim {
        let xy = ctx.xy(victim, sx, sy);
        ctx.wu(victim, format!("Partisans take over {xy}!"));
    }
}

/// 4.4.1 effadv(): an adverb for a damage percentage.
fn effadv(n: i32) -> &'static str {
    ["minimally", "partially", "moderately", "completely"][(n.clamp(0, 99) / 25) as usize]
}

/// 4.4.1 sect_damage() without the unit/plane spill-over.
fn sect_damage(s: &mut Sector, dam: i32) {
    if dam <= 0 { return; }
    let dam = dam.min(100);
    s.effic = damage(s.effic as i32, dam) as i8;
    s.avail = damage(s.avail as i32, dam) as i16;
    s.road = damage(s.road as i32, dam) as u8;
    s.rail = damage(s.rail as i32, dam) as u8;
    s.defense = damage(s.defense as i32, dam) as u8;
    if s.mobil > 0 {
        s.mobil = damage(s.mobil as i32, dam) as i8;
    }
    item_damage(dam, &mut s.items, 1.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hap_fact_matches_441() {
        assert_eq!(hap_fact(0.0, 0.0), 1.0);
        assert_eq!(hap_fact(5.0, 0.0), 2.0);
        assert_eq!(hap_fact(0.0, 5.0), 0.8);
        assert_eq!(hap_fact(10.0, 5.0), 2.0);
        assert_eq!(hap_fact(6.0, 5.0), 1.2);
        assert_eq!(hap_fact(1.0, 5.0), 0.8);
    }

    #[test]
    fn morale_floor() {
        assert_eq!(land_morale_floor(0.0), 42);
        assert_eq!(land_morale_floor(12.7), 30);
    }

    #[test]
    fn land_mil_table_covers_all_types() {
        assert_eq!(LAND_MIL.len(), LandChr::count());
    }
}
