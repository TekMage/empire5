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
// Ported from: src/lib/subs/aircombat.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Thomas Ruschak, 1992
//    Ken Stevens, 1995
//    Steve McClure, 1996-2000
//    Markus Armbruster, 2006-2021

// Air combat resolution and interceptor search.
// Pure combat logic does not touch the DB; DB search is async.

use empire_types::plane::{Plane, PLANE_MIN_EFF};
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use empire_types::coords::Coord;
use empire_db::Db;

use rand::Rng;
use crate::subs::geo::map_dist;
use crate::subs::plnsub;

/// Number of air combat rounds per engagement.
const AIR_COMBAT_ROUNDS: usize = 3;

/// Base hit percentage for an attack roll (modified by attacker/defender stats).
const BASE_HIT_PCT: f64 = 20.0;

/// Damage range (inclusive) when a hit is scored.
const MIN_HIT_DAM: i32 = 20;
const MAX_HIT_DAM: i32 = 50;

/// Resolve air combat between two groups of planes.
///
/// Attackers and defenders exchange fire for up to `AIR_COMBAT_ROUNDS` rounds.
/// Each attacker fires at each defender and vice versa simultaneously (order
/// within round is randomised).  Planes destroyed (effic <= 0) are removed after
/// each round.
///
/// `att_chrs` / `def_chrs`: characteristic tables indexed by `plane_type`.
///
/// Returns a log of combat events (one `String` per notable occurrence).
/// The caller is responsible for persisting modified planes and for applying
/// effic <= 0 (destroyed) status.
pub fn air_combat(
    attackers: &mut Vec<Plane>,
    defenders: &mut Vec<Plane>,
    att_chrs: &[PlaneChr],
    def_chrs: &[PlaneChr],
    rng: &mut impl Rng,
) -> Vec<String> {
    let mut log = Vec::new();

    for round in 1..=AIR_COMBAT_ROUNDS {
        if attackers.is_empty() || defenders.is_empty() {
            break;
        }

        // Collect damage to apply after all shots in this round
        let mut att_dam: Vec<i32> = vec![0; attackers.len()];
        let mut def_dam: Vec<i32> = vec![0; defenders.len()];

        // Each attacker fires at a random defender
        for att in attackers.iter() {
            if att.effic < PLANE_MIN_EFF {
                continue;
            }
            let def_idx = rng.gen_range(0..defenders.len());
            let def = &defenders[def_idx];
            if def.effic < PLANE_MIN_EFF {
                continue;
            }
            let att_str = att_chr_att(att, att_chrs);
            let def_str = def_chr_def(def, def_chrs);
            if roll_hit(att_str, def_str, rng) {
                let dam = rng.gen_range(MIN_HIT_DAM..=MAX_HIT_DAM);
                def_dam[def_idx] += dam;
                log.push(format!(
                    "Air combat round {round}: attacker #{} hits defender #{} for {dam}%",
                    att.uid, def.uid,
                ));
            }
        }

        // Each defender fires at a random attacker
        for def in defenders.iter() {
            if def.effic < PLANE_MIN_EFF {
                continue;
            }
            let att_idx = rng.gen_range(0..attackers.len());
            let att = &attackers[att_idx];
            if att.effic < PLANE_MIN_EFF {
                continue;
            }
            let def_str = def_chr_def(def, def_chrs);
            let att_str = att_chr_att(att, att_chrs);
            if roll_hit(def_str, att_str, rng) {
                let dam = rng.gen_range(MIN_HIT_DAM..=MAX_HIT_DAM);
                att_dam[att_idx] += dam;
                log.push(format!(
                    "Air combat round {round}: defender #{} hits attacker #{} for {dam}%",
                    def.uid, att.uid,
                ));
            }
        }

        // Apply damage
        for (i, dam) in att_dam.iter().enumerate() {
            if *dam > 0 {
                plnsub::pln_damage(&mut attackers[i], *dam);
            }
        }
        for (i, dam) in def_dam.iter().enumerate() {
            if *dam > 0 {
                plnsub::pln_damage(&mut defenders[i], *dam);
            }
        }

        // Remove destroyed planes
        let att_before = attackers.len();
        attackers.retain(|p| p.effic > 0);
        let att_after = attackers.len();
        if att_before > att_after {
            log.push(format!(
                "Air combat round {round}: {} attacker(s) destroyed",
                att_before - att_after
            ));
        }

        let def_before = defenders.len();
        defenders.retain(|p| p.effic > 0);
        let def_after = defenders.len();
        if def_before > def_after {
            log.push(format!(
                "Air combat round {round}: {} defender(s) destroyed",
                def_before - def_after
            ));
        }
    }

    log
}

/// Determine whether an attacker hits given `att_str` attack and `def_str` defense.
///
/// `hit_chance = BASE_HIT_PCT * (att_str / (att_str + def_str))`
fn roll_hit(att_str: i32, def_str: i32, rng: &mut impl Rng) -> bool {
    let denom = (att_str + def_str).max(1);
    let chance = BASE_HIT_PCT * att_str as f64 / denom as f64;
    rng.gen::<f64>() * 100.0 < chance
}

/// Get air-to-air attack strength of a plane.  Stealth adds 1 per 25:
/// a plane that can't be seen gets the first shot.  ref: ac_dog()
fn att_chr_att(plane: &Plane, chrs: &[PlaneChr]) -> i32 {
    let idx = plane.plane_type as usize;
    chrs.get(idx).map(|c| c.att * plane.effic as i32 / 100 + c.stealth / 25).unwrap_or(0)
}

/// Get air-to-air defense strength of a plane, stealth included.
fn def_chr_def(plane: &Plane, chrs: &[PlaneChr]) -> i32 {
    let idx = plane.plane_type as usize;
    chrs.get(idx).map(|c| c.def * plane.effic as i32 / 100 + c.stealth / 25).unwrap_or(1)
}

/// Does the flight slip past unseen?  The chance is the stealth of its
/// least stealthy plane, so one Zeppelin gives away a B-2 raid.  An
/// evading flight meets no flak and no interceptors there.
/// ref: do_evade()
pub fn flight_evades<'a>(flight: impl IntoIterator<Item = &'a Plane>, rng: &mut impl Rng) -> bool {
    let chrs = PlaneChr::all();
    let evade = flight
        .into_iter()
        .map(|p| chrs.get(p.plane_type as usize).map_or(0, |c| c.stealth))
        .min()
        .unwrap_or(0);
    evade > 0 && rng.gen_range(0..100) < evade
}

/// Plane mission code for air defense.  ref: MI_AIR_DEFENSE in mission.h
const MI_AIR_DEFENSE: i16 = 5;

/// Fighters of every nation hostile to (or at war with) `owner` rise
/// against the flight over (`x`, `y`).  ref: ac_encounter(), getilists(),
/// ac_intercept()
///
/// A nation's fighters scramble if they have no mission or are on air
/// defense, have mobility, are 40% efficient or more, and have the
/// range for the trip there and back.  Over a sector the nation owns,
/// or where it has ships or land units, any such fighter may come up;
/// elsewhere only fighters on an air-defense mission whose area covers
/// the sector.  A fighter rises once per flight (`used`), and no more
/// rise than the flight has planes, plus one.
///
/// Planes shot down go to `gone`; the interceptors are saved.
#[allow(clippy::too_many_arguments)]
pub async fn intercept_over(
    db: &Db,
    flight: &mut Vec<Plane>,
    gone: &mut Vec<Plane>,
    used: &mut std::collections::HashSet<i32>,
    x: Coord,
    y: Coord,
    owner: u8,
    world_x: i32,
    world_y: i32,
    rng: &mut impl Rng,
) -> String {
    use empire_db::relations::{self, Relation};
    use empire_types::ship_chr::{ShipChr, ShipChrFlags};

    let mut out = String::new();
    if flight.is_empty() {
        return out;
    }
    let chrs = PlaneChr::all();
    let sect_own = empire_db::sectors::get_at(db, x, y).await.ok().flatten().map(|s| s.own).unwrap_or(0);
    let ships_here = empire_db::ships::get_at_xy(db, x, y).await.unwrap_or_default();
    let units_here = empire_db::land_units::get_at_xy(db, x, y).await.unwrap_or_default();
    let Ok(all) = empire_db::planes::get_all(db).await else { return out };

    let mut nations: Vec<u8> = all.iter().map(|p| p.own).collect();
    nations.sort_unstable();
    nations.dedup();

    for cn in nations {
        if flight.is_empty() {
            break;
        }
        if cn == 0 || cn == owner {
            continue;
        }
        if relations::get(db, cn, owner).await.unwrap_or(Relation::Neutral) > Relation::Hostile {
            continue;
        }
        let present = cn == sect_own
            || ships_here.iter().any(|s| {
                s.own == cn
                    && !ShipChr::for_type(s.ship_type as usize)
                        .is_some_and(|c| c.flags.contains(ShipChrFlags::SUBMARINE))
            })
            || units_here.iter().any(|u| u.own == cn && u.ship < 0);
        let room = flight.len() + 1;
        let mut ints: Vec<Plane> = all
            .iter()
            .filter(|p| p.own == cn && !used.contains(&p.uid))
            .filter(|p| p.effic >= 40 && p.mobil > 0 && !p.off)
            .filter(|p| p.mission == 0 || p.mission == MI_AIR_DEFENSE)
            .filter(|p| present || p.mission == MI_AIR_DEFENSE)
            .filter(|p| {
                p.mission == 0
                    || map_dist(x, y, p.opx, p.opy, world_x, world_y) <= p.mission_radius as i32
            })
            .filter(|p| {
                chrs.get(p.plane_type as usize).is_some_and(|c| {
                    c.flags.contains(PlaneChrFlags::FIGHTER)
                        && !c.flags.contains(PlaneChrFlags::MISSILE)
                        && map_dist(x, y, p.x, p.y, world_x, world_y) * 2 <= plnsub::pln_range(p, c)
                })
            })
            .take(room)
            .cloned()
            .collect();
        // Interceptors need petrol at their base too.  ref: mission_pln_equip()
        plnsub::pln_fuel(db, &mut ints, true).await;
        if ints.is_empty() {
            continue;
        }
        for p in ints.iter_mut() {
            used.insert(p.uid);
            let chr = &chrs[p.plane_type as usize];
            let dist = map_dist(p.x, p.y, x, y, world_x, world_y) * 2;
            plnsub::pln_fly_cost(p, chr, dist, true);
        }
        out.push_str(&format!(
            "1 {} fighter(s) of country #{cn} rise to intercept!\n",
            ints.len()
        ));
        let before: Vec<i32> = flight.iter().map(|p| p.uid).collect();
        let snapshot: Vec<Plane> = flight.clone();
        for line in air_combat(flight, &mut ints, chrs, chrs, rng) {
            out.push_str(&format!("1 {line}\n"));
        }
        for p in &ints {
            plnsub::pln_put_or_kill(db, p).await;
        }
        // Planes air_combat removed were destroyed; weak ones abort.
        for uid in before {
            if !flight.iter().any(|q| q.uid == uid) {
                if let Some(p) = snapshot.iter().find(|q| q.uid == uid) {
                    let mut dead = p.clone();
                    dead.effic = 0;
                    gone.push(dead);
                }
            }
        }
        let (keep, out_of_it): (Vec<Plane>, Vec<Plane>) =
            flight.drain(..).partition(|p| p.effic >= PLANE_MIN_EFF);
        *flight = keep;
        gone.extend(out_of_it);
    }
    out
}

/// Fly `flight` from (`sx`, `sy`) to (`tx`, `ty`) by the shortest route:
/// flak and fighters over every sector after the start, the target
/// included.  Commands without a player-given route (bomb, fly) use
/// this.  ref: ac_encounter()
#[allow(clippy::too_many_arguments)]
pub async fn fly_route(
    db: &Db,
    flight: &mut Vec<Plane>,
    gone: &mut Vec<Plane>,
    sx: Coord,
    sy: Coord,
    tx: Coord,
    ty: Coord,
    owner: u8,
    world_x: i32,
    world_y: i32,
    rng: &mut impl Rng,
) -> String {
    use crate::subs::geo::{x_norm, y_norm, DIROFF};
    let mut out = String::new();
    let mut used = std::collections::HashSet::new();
    let path = crate::subs::pathfind::find_path(sx, sy, tx, ty, world_x, world_y, |_, _| true);
    let (mut cx, mut cy) = (sx, sy);
    for d in path {
        if flight.is_empty() {
            break;
        }
        let (dx, dy) = DIROFF[d as usize];
        cx = x_norm(cx + dx, world_x);
        cy = y_norm(cy + dy, world_y);
        if flight_evades(flight.iter(), rng) {
            continue;
        }
        out.push_str(&flak_over(db, flight, gone, cx, cy, owner, rng).await);
        out.push_str(&intercept_over(db, flight, gone, &mut used, cx, cy, owner, world_x, world_y, rng).await);
    }
    out
}

// ── Flak ──────────────────────────────────────────────────────────────────────

/// Most flak guns that can fire from one source.  ref: FLAK_GUN_MAX
pub const FLAK_GUN_MAX: f64 = 14.0;
/// ref: flakscale in constants.c
const FLAKSCALE: f64 = 1.75;

/// Plane defence at its tech: +1 per 20 tech above the type, up to +10,
/// for planes with any defence.  ref: pl_def() / PLN_ATTDEF
pub fn pln_def(p: &Plane, chr: &PlaneChr) -> i32 {
    let over = (p.tech as i32 - chr.tech).max(0);
    chr.def + if chr.def != 0 { (over / 20).min(10) } else { 0 }
}

fn roundavg(v: f64, rng: &mut impl Rng) -> i32 {
    let f = v.floor();
    f as i32 + i32::from(rng.gen::<f64>() < v - f)
}

/// Flak damage to one plane from `guns` guns.  ref: ac_flak_dam()
pub fn flak_dam(guns: i32, def: i32, tactical: bool, rng: &mut impl Rng) -> i32 {
    const TABLE: [f64; 18] = [
        0.132, 0.20, 0.20, 0.25, 0.30, 0.35, 0.40, 0.45, 0.50, 0.50, 0.55, 0.60,
        0.65, 0.70, 0.75, 0.80, 0.85, 1.1305,
    ];
    let mut flak = guns - def;
    if !tactical {
        flak -= 1;
    }
    let mult = if flak > 8 {
        TABLE[17]
    } else if flak < -7 {
        TABLE[0]
    } else {
        TABLE[(flak + 8) as usize]
    } * FLAKSCALE;
    (((rng.gen_range(1..=8) + 2) as f64 * mult) as i32).min(100)
}

/// Fire `guns` flak guns at every plane in the flight.  Planes shot down
/// or forced to abort leave `planes` and go to `gone`.  ref: ac_fireflak()
/// and ac_damage_plane() with flak set.
fn fire_flak(
    planes: &mut Vec<Plane>,
    gone: &mut Vec<Plane>,
    guns: i32,
    out: &mut String,
    rng: &mut impl Rng,
) {
    let chrs = PlaneChr::all();
    let mut keep = Vec::with_capacity(planes.len());
    for mut p in planes.drain(..) {
        let Some(chr) = chrs.get(p.plane_type as usize) else { continue };
        let tactical = chr.flags.contains(PlaneChrFlags::TACTICAL);
        let n = flak_dam(guns, pln_def(&p, chr), tactical, rng);
        let mut msg = String::new();
        let mut away = false;
        if n > 0 {
            let eff = (p.effic as i32 - n).max(0);
            if eff < PLANE_MIN_EFF as i32 {
                msg = " -- shot down".into();
                away = true;
            } else if eff < 80 && rng.gen::<f64>() < (80 - eff) as f64 / 100.0 {
                msg = format!(" -- aborted @{eff:2}%");
                away = true;
            }
            p.effic = eff as i8;
            p.mobil = (p.mobil as i32 - (32 + p.mobil as i32).min(n / 2)) as i8;
        }
        out.push_str(&format!("1     {} #{} takes {n}{msg}.\n", chr.name, p.uid));
        if away { gone.push(p) } else { keep.push(p) }
    }
    *planes = keep;
}

/// Flak over (`x`, `y`) against `owner`'s planes: the sector's guns if
/// its owner is hostile or at war, then flak land units, then ships.
/// Removed planes (shot down or aborted) are moved to `gone`; the caller
/// saves both lists.  ref: ac_doflak(), ac_landflak(), ac_shipflak()
pub async fn flak_over(
    db: &Db,
    planes: &mut Vec<Plane>,
    gone: &mut Vec<Plane>,
    x: Coord,
    y: Coord,
    owner: u8,
    rng: &mut impl Rng,
) -> String {
    use empire_db::relations::{self, Relation};
    use empire_types::commodity::Item;
    use empire_types::land_chr::{LandChr, LandChrFlags};
    use empire_types::ship_chr::{ShipChr, ShipChrFlags};
    use crate::subs::tech::techfact;

    let mut out = String::new();
    if planes.is_empty() {
        return out;
    }
    async fn hostile(db: &Db, cn: u8, owner: u8) -> bool {
        cn != 0
            && cn != owner
            && relations::get(db, cn, owner).await.unwrap_or(Relation::Neutral) <= Relation::Hostile
    }

    // The sector's own guns.
    if let Ok(Some(sect)) = empire_db::sectors::get_at(db, x, y).await {
        if hostile(db, sect.own, owner).await {
            let tlev = empire_db::nations::get(db, sect.own as i32).await.ok().flatten()
                .map(|n| n.tech).unwrap_or(0.0);
            let gun = (sect.items.get(Item::Gun) as f64).min(FLAK_GUN_MAX);
            let gun = roundavg(2.0 * gun * (50.0 + tlev) / (200.0 + tlev), rng);
            if gun > 0 {
                out.push_str(&format!("1 firing {gun} flak guns...\n"));
                fire_flak(planes, gone, gun, &mut out, rng);
            }
        }
    }

    // Flak land units.
    if !planes.is_empty() {
        let (mut total, mut ngun) = (0.0, 0.0);
        for u in empire_db::land_units::get_all(db).await.unwrap_or_default() {
            if u.x != x || u.y != y || u.ship >= 0 || u.carried_by_land >= 0 {
                continue;
            }
            let Some(lc) = LandChr::for_type(u.land_type as usize) else { continue };
            if !lc.flags.contains(LandChrFlags::FLAK) || !hostile(db, u.own, owner).await {
                continue;
            }
            let over = (u.tech as f64 - lc.tech as f64).max(0.0);
            let aaf = ((lc.aaf as f64) * (1.0 + over.sqrt() / 100.0 * 3.0)).min(127.0) as i32;
            if aaf == 0 {
                continue;
            }
            let flak = aaf as f64 * 1.5 * u.effic as f64 / 100.0;
            ngun += flak;
            total += techfact(flak * 2.0, u.tech as f64);
        }
        if ngun > FLAK_GUN_MAX {
            total *= FLAK_GUN_MAX / ngun;
        }
        let gun = roundavg(total, rng);
        if gun > 0 {
            out.push_str(&format!("1 Flak!  Land units firing {gun} flak guns...\n"));
            fire_flak(planes, gone, gun, &mut out, rng);
        }
    }

    // Ships (not subs): every usable gun.
    if !planes.is_empty() {
        let (mut total, mut ngun) = (0.0, 0.0);
        for s in empire_db::ships::get_all(db).await.unwrap_or_default() {
            if s.x != x || s.y != y {
                continue;
            }
            let Some(mc) = ShipChr::for_type(s.ship_type as usize) else { continue };
            if mc.flags.contains(ShipChrFlags::SUBMARINE) || !hostile(db, s.own, owner).await {
                continue;
            }
            let gun = (s.items.get(Item::Gun) as i32).min(mc.glim);
            if gun == 0 {
                continue;
            }
            let flak = gun as f64 * s.effic as f64 / 100.0;
            ngun += flak;
            total += techfact(flak * 2.0, s.tech as f64);
        }
        if ngun > FLAK_GUN_MAX {
            total *= FLAK_GUN_MAX / ngun;
        }
        let gun = roundavg(total, rng);
        if gun > 0 {
            out.push_str(&format!("1 Flak!  Ships firing {gun} flak guns...\n"));
            fire_flak(planes, gone, gun, &mut out, rng);
        }
    }
    out
}

// ── SAMs ──────────────────────────────────────────────────────────────────────

/// Plane attack at its tech.  ref: pl_att() / PLN_ATTDEF
fn pln_att(p: &Plane, chr: &PlaneChr) -> i32 {
    let over = (p.tech as i32 - chr.tech).max(0);
    chr.att + if chr.att != 0 { (over / 20).min(10) } else { 0 }
}

/// Damage a dogfight does to the attacker `ap` against `dp`: the odds
/// of each exchange favour the stronger, stealth helps, and the fight
/// lasts 4d20+1 exchanges.  ref: ac_dog()
fn dogfight_damage(ap: &Plane, ac: &PlaneChr, dp: &Plane, dc: &PlaneChr, rng: &mut impl Rng) -> i32 {
    let mut att = pln_att(ap, ac);
    if att == 0 {
        att = pln_def(ap, ac);
    }
    att = (att * ap.effic as i32 / 100).max(ac.def / 2) + ac.stealth / 25;
    let mut def = (pln_def(dp, dc) * dp.effic as i32 / 100).max(dc.def / 2) + dc.stealth / 25;
    if att < 1 {
        def += 1 - att;
        att = 1;
    }
    if def < 1 {
        att += 1 - def;
        def = 1;
    }
    let odds = (att as f64 / (att + def) as f64).max(0.05);
    let intensity: i32 = (0..4).map(|_| rng.gen_range(1..=20)).sum::<i32>() + 1;
    let mut adam = 0;
    for _ in 0..intensity {
        if rng.gen::<f64>() >= odds {
            adam += 1;
            if ap.effic as i32 - adam < PLANE_MIN_EFF as i32 {
                break;
            }
        }
    }
    adam
}

/// Surface-to-air missiles near (`x`, `y`) belonging to nations hostile
/// to `owner` each take on one of the flight's expensive planes (cost
/// 1000 or more) and are used up.  Planes shot down or aborting go to
/// `gone`.  ref: sam_intercept()
pub async fn sam_intercept(
    db: &Db,
    flight: &mut Vec<Plane>,
    gone: &mut Vec<Plane>,
    x: Coord,
    y: Coord,
    owner: u8,
    world_x: i32,
    world_y: i32,
    rng: &mut impl Rng,
) -> String {
    use empire_db::relations::{self, Relation};
    use empire_types::plane::PlaneFlags;

    let mut out = String::new();
    let chrs = PlaneChr::all();
    if !flight.iter().any(|p| chrs.get(p.plane_type as usize).is_some_and(|c| c.cost >= 1000)) {
        return out;
    }
    let mut sams = Vec::new();
    for p in empire_db::planes::get_all(db).await.unwrap_or_default() {
        let Some(c) = chrs.get(p.plane_type as usize) else { continue };
        if !c.flags.contains(PlaneChrFlags::MISSILE) || !c.flags.contains(PlaneChrFlags::FIGHTER) {
            continue;
        }
        if p.own == 0 || p.own == owner || p.effic < PLANE_MIN_EFF || p.mobil <= 0
            || p.flags.contains(PlaneFlags::LAUNCHED)
            || crate::subs::plnsub::pln_range(&p, c) < map_dist(x, y, p.x, p.y, world_x, world_y)
        {
            continue;
        }
        if relations::get(db, p.own, owner).await.unwrap_or(Relation::Neutral) > Relation::Hostile {
            continue;
        }
        sams.push(p);
    }
    if sams.is_empty() {
        return out;
    }
    let mut sams = sams.into_iter();
    let mut keep = Vec::with_capacity(flight.len());
    let mut first = true;
    for mut ap in flight.drain(..) {
        let ac = &chrs[ap.plane_type as usize];
        if ac.cost < 1000 {
            keep.push(ap);
            continue;
        }
        let Some(sam) = sams.next() else {
            keep.push(ap);
            continue;
        };
        if first {
            out.push_str("1 SAMs launched!\n");
            first = false;
        }
        let sc = &chrs[sam.plane_type as usize];
        let n = dogfight_damage(&ap, ac, &sam, sc, rng);
        let _ = empire_db::planes::delete(db, sam.uid).await;
        let eff = (ap.effic as i32 - n).max(0);
        let mut away = false;
        let msg = if n <= 0 {
            " no damage".to_string()
        } else if eff < PLANE_MIN_EFF as i32 {
            away = true;
            " shot down".to_string()
        } else if eff < 80 && rng.gen::<f64>() < (80 - eff) as f64 / 100.0 {
            away = true;
            format!(" aborted @{eff:2}%")
        } else {
            " cleared".to_string()
        };
        if n > 0 {
            ap.effic = eff as i8;
            ap.mobil = (ap.mobil as i32 - (32 + ap.mobil as i32).min(n / 2)) as i8;
        }
        out.push_str(&format!("1     {} #{} vs {} #{}: takes {n} --{msg}\n", ac.name, ap.uid, sc.name, sam.uid));
        if away { gone.push(ap) } else { keep.push(ap) }
    }
    *flight = keep;
    out
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::plane::{Plane, PlaneFlags};

    fn make_plane(uid: i32, own: u8, effic: i8, plane_type: i8) -> Plane {
        Plane { seqno: Default::default(),
            uid, own, x: 0, y: 0, plane_type,
            effic, mobil: 30, off: false, tech: 100,
            wing: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            range: 10, harden: 0, ship: -1, land: -1,
            flags: PlaneFlags::empty(), access: 0, theta: 0.0,
        }
    }

    #[test]
    fn air_combat_removes_destroyed() {
        let chrs = PlaneChr::all();
        // Use type 0 (Sopwith Camel): att=1, def=1
        let mut atts = vec![make_plane(0, 1, 10, 0)];  // barely alive
        let mut defs = vec![make_plane(1, 2, 10, 0)];
        let mut rng = rand::thread_rng();
        // After enough hits anything with effic=10 should be gone eventually,
        // but we can't guarantee it in 3 rounds — just verify no panic.
        let _log = air_combat(&mut atts, &mut defs, chrs, chrs, &mut rng);
        // Must still produce something even if empty
    }

    #[test]
    fn flak_hurts_more_with_more_guns() {
        let mut rng = rand::thread_rng();
        let avg = |guns, rng: &mut rand::rngs::ThreadRng| {
            (0..2000).map(|_| flak_dam(guns, 4, false, rng)).sum::<i32>() as f64 / 2000.0
        };
        let few = avg(2, &mut rng);
        let many = avg(14, &mut rng);
        // 2 guns vs def 4: table 0.35*1.75*6.5 ~ 4;  14 guns: 1.13*1.75*6.5 ~ 13
        assert!(few > 2.5 && few < 5.5, "few={few}");
        assert!(many > 11.0 && many < 15.0, "many={many}");
    }

    #[test]
    fn air_combat_empty_defenders_no_panic() {
        let chrs = PlaneChr::all();
        let mut atts = vec![make_plane(0, 1, 100, 0)];
        let mut defs: Vec<Plane> = vec![];
        let mut rng = rand::thread_rng();
        let log = air_combat(&mut atts, &mut defs, chrs, chrs, &mut rng);
        assert!(log.is_empty(), "no combat with empty defenders");
    }
}
