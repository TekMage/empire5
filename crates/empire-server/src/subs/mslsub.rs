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
// Ported from: src/lib/subs/mslsub.c, plus pln_hitchance()/pln_damage()
// from plnsub.c, shp_missile_defense()/shp_hardtarget() from shpsub.c and
// sectdamage() from sectdamage.c
// Known contributors to the original:
//    Ken Stevens, 1995
//    Steve McClure, 1996-2000
//    Markus Armbruster, 2004-2021

// Missiles: launching (and blowing up on the pad), hitting, and the
// defences against them -- ABMs over sectors, anti-sats against
// satellites, and anti-missile ships against marine missiles.

use rand::{Rng, SeedableRng};

use empire_db::relations::{self, Relation};
use empire_db::{land_units, planes, sectors, ships, Db};
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::plane::{Plane, PlaneFlags};
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use empire_types::sector::{Sector, SectorType};
use empire_types::ship::Ship;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use crate::subs::aircombat::pln_def;
use crate::subs::combat::sector_strength;
use crate::subs::damage::{damage, item_damage, land_damage, percent_damage, plane_damage};
use crate::subs::geo::map_dist;
use crate::subs::plnsub::{pln_load, pln_range};
use crate::subs::shpsub::{shp_speed, shp_visib};
use crate::subs::tech::techfact;

/// Missiles aimed at a sector always hit.  ref: SECT_HARDTARGET
pub const SECT_HARDTARGET: i32 = -92917;
/// Fraction of sector damage land units take.  ref: unit_damage
const UNIT_DAMAGE: f64 = 0.30;
/// Fraction of damage people and goods take.  ref: people_damage
const PEOPLE_DAMAGE: f64 = 1.0;

/// Plane accuracy at its tech (lower is better): better with tech above
/// the type's.  ref: pl_acc() / PLN_ACC
pub fn pln_acc(p: &Plane, chr: &PlaneChr) -> i32 {
    let over = (p.tech as i32 - chr.tech).max(0) as f64;
    (chr.acc as f64 * (1.0 - over.sqrt() / 50.0)) as i32
}

/// Percent chance a missile or plane hits a target of `hardtarget`.
/// ref: pln_hitchance()
pub fn pln_hitchance(p: &Plane, chr: &PlaneChr, hardtarget: i32, ship: bool) -> i32 {
    let t = p.tech as f64;
    let ct = chr.tech as f64;
    let denom = t - ct / 2.0;
    let tfact = if denom > 0.0 { (t - ct) / denom } else { 0.0 };
    let mut acc = pln_acc(p, chr);
    if ship {
        if chr.flags.contains(PlaneChrFlags::ASW) {
            acc -= 20;
        }
        if !chr.flags.contains(PlaneChrFlags::TACTICAL) {
            acc += 35;
        }
    }
    let raw = p.effic as f64 * (1.0 - 0.1 * tfact) * (1.0 - acc as f64 / 100.0);
    let mut h = raw as i64 - hardtarget as i64;
    if h < 20 {
        h = 5 + (300.0 / (40.0 - h as f64)).round() as i64;
    }
    h.min(100) as i32
}

/// Damage a missile or bomb does: roll per point of load, more on good
/// aim, doubled when the weapon suits the job (`strategic` for sectors,
/// pin-point weapons -- tactical planes and marine missiles -- for
/// ships).  ref: pln_damage()
pub fn pln_damage(p: &Plane, chr: &PlaneChr, strategic: bool, rng: &mut impl Rng) -> i32 {
    let load = pln_load(p, chr);
    if load <= 0 {
        return 0;
    }
    let mut i = (rng.gen_range(1..=load) + 1).min(load);
    let pinbomber = if chr.flags.contains(PlaneChrFlags::MISSILE) {
        chr.flags.contains(PlaneChrFlags::MARINE)
    } else {
        chr.flags.contains(PlaneChrFlags::TACTICAL)
    };
    let acc = pln_acc(p, chr);
    let (effective, aim) = if strategic {
        (!pinbomber, 30 + if pinbomber { acc } else { 100 - acc })
    } else {
        (pinbomber, 100 - acc)
    };
    let mut dam = 0;
    while i > 0 {
        i -= 1;
        dam += rng.gen_range(1..=6);
        let hitroll = rng.gen_range(1..=100);
        dam += if hitroll >= 90 { 8 } else if hitroll < aim { 5 } else { 1 };
    }
    if effective { dam * 2 } else { dam }
}

/// How hard a ship is to hit: fast ships at sea are harder, visible
/// ones easier.  ref: shp_hardtarget()
pub fn shp_hardtarget(ship: &Ship, mchr: &ShipChr, at_sea: bool) -> i32 {
    let mut vis = shp_visib(ship, mchr);
    if mchr.flags.contains(ShipChrFlags::SUBMARINE) {
        vis *= 4.0;
    }
    let onsea = if at_sea { 1.0 } else { 0.0 };
    (ship.effic as f64 / 100.0 * (20.0 + shp_speed(mchr, ship.tech) * onsea / 2.0 - vis)) as i32
}

/// Does the missile blow up on the launch pad?  Damaged and low-tech
/// missiles are riskier.  ref: msl_launch()
pub fn launch_explodes(p: &Plane, rng: &mut impl Rng) -> bool {
    let chance = (0.05 + (100 - p.effic as i32) as f64 / 100.0) * (1.0 - techfact(1.0, p.tech as f64));
    rng.gen::<f64>() < chance
}

/// Where the missile goes up from, for the launch report.
pub async fn launch_site(db: &Db, p: &Plane) -> (String, bool) {
    if p.ship >= 0 {
        if let Ok(Some(s)) = ships::get(db, p.ship).await {
            let sub = ShipChr::for_type(s.ship_type as usize)
                .is_some_and(|c| c.flags.contains(ShipChrFlags::SUBMARINE));
            let name = ShipChr::for_type(s.ship_type as usize).map_or("ship", |c| c.name);
            return (format!("{name} #{}", s.uid), sub);
        }
    }
    if p.harden > 0 {
        ("missile silo".into(), false)
    } else {
        ("launch pad".into(), false)
    }
}

async fn hostile_to(db: &Db, own: u8, attacker: u8) -> bool {
    own != 0
        && own != attacker
        && relations::get(db, own, attacker).await.unwrap_or(Relation::Neutral) < Relation::Neutral
}

/// Defensive missiles of `kind` (ABM or anti-sat) able to reach (x, y)
/// against `attacker`: the target owner's first, two at most.
/// ref: msl_sel(), msl_intercept()
async fn pick_interceptors(
    db: &Db,
    kind: PlaneChrFlags,
    x: Coord,
    y: Coord,
    target_own: u8,
    attacker: u8,
    wx: i32,
    wy: i32,
) -> Vec<Plane> {
    let chrs = PlaneChr::all();
    let mut found = Vec::new();
    for p in planes::get_all(db).await.unwrap_or_default() {
        let Some(c) = chrs.get(p.plane_type as usize) else { continue };
        if !c.flags.contains(PlaneChrFlags::MISSILE) || !c.flags.contains(kind) {
            continue;
        }
        if p.effic < 100 || p.mobil <= 0 || p.flags.contains(PlaneFlags::LAUNCHED) {
            continue;
        }
        if pln_range(&p, c) < map_dist(x, y, p.x, p.y, wx, wy) {
            continue;
        }
        if !hostile_to(db, p.own, attacker).await {
            continue;
        }
        found.push(p);
    }
    found.sort_by_key(|p| p.own != target_own);
    found.truncate(2);
    found
}

/// Try to shoot down incoming missile `msl` with up to two defensive
/// missiles of `kind`.  Interceptors are used up either way.  Returns
/// true if `msl` is destroyed.  ref: msl_intercept()
#[allow(clippy::too_many_arguments)]
pub async fn msl_intercept(
    db: &Db,
    msl: &Plane,
    kind: PlaneChrFlags,
    x: Coord,
    y: Coord,
    target_own: u8,
    wx: i32,
    wy: i32,
    rng: &mut impl Rng,
    out: &mut String,
) -> Option<u8> {
    let chrs = PlaneChr::all();
    let (att_name, def_name) = if kind == PlaneChrFlags::ABM {
        ("warhead", "abm")
    } else {
        ("satellite", "a-sat missile")
    };
    let irv = pick_interceptors(db, kind, x, y, target_own, msl.own, wx, wy).await;
    if irv.is_empty() {
        return None;
    }
    let msl_def = chrs.get(msl.plane_type as usize).map_or(0, |c| pln_def(msl, c));
    let mut killer = None;
    for mut ip in irv {
        let c = &chrs[ip.plane_type as usize];
        out.push_str(&format!("1 {def_name} launched in defense!\n"));
        if launch_explodes(&ip, rng) {
            out.push_str(&format!("1 \tKABOOOOM!  The {def_name} explodes on launch!\n"));
        } else {
            let h = pln_hitchance(&ip, c, msl_def, false);
            let hit = rng.gen_range(0..100) < h;
            out.push_str(&format!("1 \t{h}% hit chance...{}\n", if hit { "HIT!" } else { "miss" }));
            if hit {
                out.push_str(&format!("1 {att_name} destroyed by {def_name}!\n"));
                killer = Some(ip.own);
            }
        }
        ip.effic = 0;
        let _ = planes::delete(db, ip.uid).await;
        if killer.is_some() {
            return killer;
        }
    }
    out.push_str(&format!("1 {att_name} made it through {def_name} defenses!\n"));
    None
}

/// Anti-missile ships within a sector of (x, y) fire at an incoming
/// marine missile: two shells each, until one hits.  Returns the
/// defending ship's owner if the missile is destroyed.
/// ref: shp_missile_defense()
pub async fn shp_missile_defense(
    ctx: &crate::commands::ctx::CmdCtx<'_>,
    x: Coord,
    y: Coord,
    attacker: u8,
    hardtarget: i32,
    wx: i32,
    wy: i32,
    rng: &mut impl Rng,
    out: &mut String,
) -> Option<u8> {
    let db = ctx.db;
    for mut s in ships::get_all(db).await.unwrap_or_default() {
        if map_dist(s.x, s.y, x, y, wx, wy) > 1 {
            continue;
        }
        let Some(mc) = ShipChr::for_type(s.ship_type as usize) else { continue };
        if !mc.flags.contains(ShipChrFlags::ANTI_MISSILE) || !hostile_to(db, s.own, attacker).await {
            continue;
        }
        if s.effic < 60 || s.items.get(Item::Milit) < 1 || s.items.get(Item::Gun) < 1 {
            continue;
        }
        let mut srng = rand::rngs::StdRng::from_entropy();
        if !crate::subs::supply::shp_supply(ctx, &mut s, Item::Shell, 2, &mut srng).await {
            continue;
        }
        s.items.add(Item::Shell, -2);
        let _ = ships::put(db, &s).await;
        let gun = (s.items.get(Item::Gun) as i32).min(mc.glim) as f64;
        let eff = s.effic as f64 / 100.0;
        let teff = s.tech as f64 / (s.tech as f64 + 200.0);
        let h = ((gun * eff * teff * 4.5) as i32 - hardtarget).clamp(0, 100);
        let hit = rng.gen_range(0..100) < h;
        out.push_str(&format!(
            "1 {} #{} anti-missile system activated...{}\n",
            mc.name, s.uid,
            if hit { "KABOOOM!! Missile destroyed" } else { "SWOOSH!!  anti-missile system failed!!" }
        ));
        if hit {
            return Some(s.own);
        }
    }
    None
}

/// Damage a sector and what's in it: the sector by its strength, land
/// units at 30%, and planes on the ground at a seventh of that.
/// Returns the percentage damage to the sector.  ref: sectdamage()
pub async fn sectdamage(db: &Db, sect: &mut Sector, dam: i32) -> i32 {
    let dam = (dam as f64 / sector_strength(sect)).round() as i32;
    let pct = percent_damage(dam).min(100);
    if pct > 0 {
        sect.effic = damage(sect.effic as i32, pct) as i8;
        sect.avail = damage(sect.avail as i32, pct) as i16;
        sect.road = damage(sect.road as i32, pct) as u8;
        sect.rail = damage(sect.rail as i32, pct) as u8;
        sect.defense = damage(sect.defense as i32, pct) as u8;
        if sect.mobil > 0 {
            sect.mobil = damage(sect.mobil as i32, pct) as i8;
        }
        item_damage(pct, &mut sect.items, PEOPLE_DAMAGE);
    }

    let udam = (100.0 * (dam as f64 * UNIT_DAMAGE) / (dam as f64 * UNIT_DAMAGE + 100.0)).round() as i32;
    if udam <= 0 {
        return pct;
    }
    for mut u in land_units::get_all(db).await.unwrap_or_default() {
        if u.own == 0 || u.x != sect.x || u.y != sect.y || u.ship >= 0 || u.carried_by_land >= 0 {
            continue;
        }
        let spy = LandChr::for_type(u.land_type as usize)
            .is_some_and(|c| c.flags.contains(LandChrFlags::SPY));
        land_damage(&mut u, udam, spy, PEOPLE_DAMAGE);
        let _ = land_units::put(db, &u).await;
    }
    let pdam = udam / 7;
    if pdam > 0 {
        for mut p in planes::get_all(db).await.unwrap_or_default() {
            if p.own == 0 || p.x != sect.x || p.y != sect.y || p.ship >= 0 || p.land >= 0
                || p.flags.contains(PlaneFlags::LAUNCHED)
            {
                continue;
            }
            plane_damage(&mut p, pdam);
            crate::subs::plnsub::pln_put_or_kill(db, &p).await;
        }
    }
    pct
}

/// Is (x, y) open sea?  For ship hardness.
pub async fn at_sea(db: &Db, x: Coord, y: Coord) -> bool {
    matches!(sectors::get_at(db, x, y).await, Ok(Some(s)) if s.sector_type == SectorType::Sea)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plane(ty: i8, tech: i16) -> Plane {
        Plane { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0, plane_type: ty, effic: 100, mobil: 100,
            off: false, tech, wing: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            range: 20, harden: 0, ship: -1, land: -1, flags: PlaneFlags::empty(),
            access: 0, theta: 0.0,
        }
    }

    #[test]
    fn sector_missiles_always_hit() {
        let chrs = PlaneChr::all();
        assert_eq!(pln_hitchance(&plane(28, 145), &chrs[28], SECT_HARDTARGET, false), 100);
    }

    #[test]
    fn harpoon_hit_chance_is_moderate() {
        let chrs = PlaneChr::all();
        // Harpoon acc 50 at its own tech vs a hardness-10 ship: 50 - 10 = 40.
        assert_eq!(pln_hitchance(&plane(26, 160), &chrs[26], 10, true), 40);
    }
}
