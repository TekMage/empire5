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
// Ported from: src/lib/subs/plnsub.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Thomas Ruschak, 1992
//    Ken Stevens, 1995
//    Steve McClure, 1998-2000
//    Markus Armbruster, 2006-2021

// Plane subsystem — capability checks, bomb effectiveness, fuel use.
// All functions are pure (no I/O, no DB).

use empire_types::plane::{Plane, PLANE_MIN_EFF};
use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};
use super::damage;

/// Minimum mobility required to fly a mission.
const MIN_PLANE_MOBIL: i8 = 0;

/// Efficiency a plane needs to take off.  ref: pln_sel() ("must be 40%")
pub const PLANE_FLY_EFF: i8 = 40;

/// "<type> #<uid>".  ref: prplane()
pub fn prplane(p: &Plane) -> String {
    let name = PlaneChr::for_type(p.plane_type as usize).map_or("plane", |c| c.name);
    format!("{name} #{}", p.uid)
}

/// Return true if the plane can take off: at least 40% efficient, some
/// mobility, not stopped.  ref: pln_sel()
pub fn pln_capable(plane: &Plane, _pchr: &PlaneChr) -> bool {
    plane.effic >= PLANE_FLY_EFF && plane.mobil > MIN_PLANE_MOBIL && !plane.off
}

/// Longest range the plane's tech allows: extra tech over the type's
/// adds log2 of it.  ref: pln_range_max() / PLN_RAN
pub fn pln_range_max(plane: &Plane, pchr: &PlaneChr) -> i32 {
    let t = (plane.tech as i32 - pchr.tech).max(0);
    if t == 0 {
        return pchr.range;
    }
    (pchr.range as f64 + (t as f64).log2()) as i32
}

/// The range the plane will actually fly: its tech maximum, or less if
/// the player lowered it with 'range'.  ref: pln_range
pub fn pln_range(plane: &Plane, pchr: &PlaneChr) -> i32 {
    (plane.range as i32).min(pln_range_max(plane, pchr))
}

/// Mobility a sortie of `dist` sectors costs.  Escorts and interceptors
/// pay half the distance part.  ref: pln_mobcost()
pub fn pln_mobcost(dist: i32, plane: &Plane, pchr: &PlaneChr, escort: bool) -> i32 {
    let mut cost = 20.0 / (plane.effic.max(1) as f64 / 100.0);
    if escort {
        cost /= 2.0;
    }
    let max = pln_range_max(plane, pchr).max(1) as f64;
    (cost * dist as f64 / max + 5.0 + 0.5).floor() as i32
}

/// Charge the plane for a sortie of `dist` sectors.  ref: pln_arm()
pub fn pln_fly_cost(plane: &mut Plane, pchr: &PlaneChr, dist: i32, escort: bool) {
    let cost = pln_mobcost(dist, plane, pchr, escort);
    plane.mobil = (plane.mobil as i32 - cost).max(-127) as i8;
}

/// Where a plane draws its petrol from: the carrier, the carrying land
/// unit, or the sector it sits in.  ref: pln_equip()
enum FuelBase {
    Ship(i32),
    Land(i32),
    Sect(empire_types::Coord, empire_types::Coord),
}

fn fuel_base(p: &Plane) -> FuelBase {
    if p.ship >= 0 {
        FuelBase::Ship(p.ship)
    } else if p.land >= 0 {
        FuelBase::Land(p.land)
    } else {
        FuelBase::Sect(p.x, p.y)
    }
}

/// Fuel the planes for a sortie: each takes its type's fuel in petrol
/// from its base.  Planes whose base runs dry are dropped from `planes`,
/// with a note for each in the returned text (lines prefixed "1 ").
/// `quiet` drops them silently (interceptors).  ref: pln_equip(),
/// mission_pln_equip()
pub async fn pln_fuel(
    db: &empire_db::Db,
    planes: &mut Vec<Plane>,
    quiet: bool,
) -> String {
    use empire_db::{land_units, sectors, ships};
    use empire_types::commodity::Item;
    use std::collections::HashMap;

    let mut out = String::new();
    // Bases are loaded once and written back once, so several planes on
    // one airfield draw down the same stock.
    let mut ship_cache: HashMap<i32, empire_types::Ship> = HashMap::new();
    let mut land_cache: HashMap<i32, empire_types::LandUnit> = HashMap::new();
    let mut sect_cache: HashMap<(empire_types::Coord, empire_types::Coord), empire_types::Sector> = HashMap::new();

    let mut kept = Vec::with_capacity(planes.len());
    for p in planes.drain(..) {
        let need = PlaneChr::for_type(p.plane_type as usize).map(|c| c.fuel).unwrap_or(0);
        if need <= 0 {
            kept.push(p);
            continue;
        }
        let items = match fuel_base(&p) {
            FuelBase::Ship(uid) => {
                if !ship_cache.contains_key(&uid) {
                    if let Ok(Some(s)) = ships::get(db, uid).await {
                        ship_cache.insert(uid, s);
                    }
                }
                ship_cache.get_mut(&uid).map(|s| &mut s.items)
            }
            FuelBase::Land(uid) => {
                if !land_cache.contains_key(&uid) {
                    if let Ok(Some(u)) = land_units::get(db, uid).await {
                        land_cache.insert(uid, u);
                    }
                }
                land_cache.get_mut(&uid).map(|u| &mut u.items)
            }
            FuelBase::Sect(x, y) => {
                let k = (x, y);
                if !sect_cache.contains_key(&k) {
                    if let Ok(Some(s)) = sectors::get_at(db, x, y).await {
                        sect_cache.insert(k, s);
                    }
                }
                sect_cache.get_mut(&k).map(|s| &mut s.items)
            }
        };
        match items {
            Some(items) if items.get(Item::Petrol) as i32 >= need => {
                items.add(Item::Petrol, -(need as i16));
                kept.push(p);
            }
            _ => {
                if !quiet {
                    out.push_str(&format!("1 Plane #{} not enough petrol there!\n", p.uid));
                }
            }
        }
    }
    *planes = kept;

    for s in ship_cache.values() {
        let _ = ships::put(db, s).await;
    }
    for u in land_cache.values() {
        let _ = land_units::put(db, u).await;
    }
    for s in sect_cache.values() {
        let _ = sectors::put(db, s).await;
    }
    out
}

/// Apply `dam` percentage damage to the plane.
/// Returns true if the plane is destroyed (effic <= 0).
///
/// Equivalent to `planedamage()` in damage.c.
/// Plane load at its tech: the type's load times log50 of the tech above
/// the type's, if that is more than 1.  ref: pl_load() / PLN_LOAD
pub fn pln_load(p: &Plane, chr: &PlaneChr) -> i32 {
    let over = (p.tech as i32 - chr.tech).max(0);
    if over == 0 {
        return chr.load;
    }
    let f = (over as f64).ln() / 50f64.ln();
    (chr.load as f64 * f.max(1.0)) as i32
}

/// Save a plane, or remove it if it was destroyed (below 10%, the
/// minimum to fly).  ref: pln_put1() / putplane()
pub async fn pln_put_or_kill(db: &empire_db::Db, plane: &Plane) {
    if plane.effic < PLANE_MIN_EFF {
        let _ = empire_db::planes::delete(db, plane.uid).await;
    } else {
        let _ = empire_db::planes::put(db, plane).await;
    }
}

pub fn pln_damage(plane: &mut Plane, dam: i32) -> bool {
    if dam <= 0 {
        return plane.effic <= 0;
    }
    let pct = damage::percent_damage(dam);
    let new_eff = damage::damage(plane.effic as i32, pct);
    plane.effic = new_eff as i8;
    plane.effic <= 0
}

/// Most an improvised bomber (a plane that is neither a bomber nor
/// tactical) can drop: half the load of the weakest real bomber.
pub const IMPROVISED_LOAD_MAX: f64 = 1.0;

/// May this plane type bomb properly?  4.4.1 lets only P_B and P_T
/// planes bomb; others here may still toss something over the side.
pub fn is_bomber(pchr: &PlaneChr) -> bool {
    pchr.flags.intersects(PlaneChrFlags::BOMBER | PlaneChrFlags::TACTICAL)
}

/// Bomb load a plane brings: its type's load for bombers and tactical
/// planes; for anything else an improvised load (grenades out the
/// window) of a quarter bomb plus a little for its cargo room, growing
/// with tech above the type's, capped at IMPROVISED_LOAD_MAX.
pub fn pln_bomb_load(plane: &Plane, pchr: &PlaneChr) -> f64 {
    if is_bomber(pchr) {
        return pchr.load as f64;
    }
    let tech_over = (plane.tech as i32 - pchr.tech).max(0) as f64;
    ((0.25 + 0.05 * pchr.load.max(0) as f64) * (1.0 + tech_over / 200.0))
        .min(IMPROVISED_LOAD_MAX)
}

/// Air-to-ground bombing effectiveness: bomb load scaled by efficiency.
/// Simplified from pln_damage() in plnsub.c.
pub fn pln_bomb_eff(plane: &Plane, pchr: &PlaneChr) -> f64 {
    if plane.effic < PLANE_MIN_EFF {
        return 0.0;
    }
    pln_bomb_load(plane, pchr) * plane.effic as f64 / 100.0
}

/// Compute intercept effectiveness for air-to-air combat.
///
/// Formula (simplified from plnsub.c):
///   `eff = (pchr.def * plane.effic) / 100`
pub fn pln_intercept_eff(plane: &Plane, pchr: &PlaneChr) -> i32 {
    if plane.effic < PLANE_MIN_EFF {
        return 0;
    }
    let base = (pchr.def * plane.effic as i32) / 100;
    base.max(0)
}

/// Return true if `plane` matches a plane-selector spec string. Shared by
/// `bomb`, `fly`, and `wingadd` so a wing letter works as a selector
/// everywhere planes are chosen, matching 4.4.1's <PLANE/WING> convention.
///
/// Accepted forms:
///   "*"        — every plane
///   "~"        — every plane with no wing assigned (the "null wing")
///   "c"        — every plane currently in wing 'c' (any single letter)
///   "5"        — plane uid 5
///   "0-5"      — plane uids 0 through 5
///   "2,14,23"  — plane uids 2, 14, and 23 (comma list; ranges allowed too)
pub fn plane_spec_matches(spec: &str, plane: &Plane) -> bool {
    let spec = spec.trim();
    if spec.is_empty() || spec == "*" {
        return true;
    }
    if spec == "~" {
        return plane.wing == ' ' || plane.wing == '\0';
    }
    if spec.len() == 1 {
        if let Some(c) = spec.chars().next() {
            if c.is_ascii_alphabetic() {
                return plane.wing == c;
            }
        }
    }
    for part in spec.split(',') {
        let part = part.trim().trim_start_matches('#');
        if let Ok(n) = part.parse::<i32>() {
            if n == plane.uid {
                return true;
            }
            continue;
        }
        if let Some((lo, hi)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<i32>(), hi.trim().parse::<i32>()) {
                if plane.uid >= lo && plane.uid <= hi {
                    return true;
                }
            }
        }
    }
    false
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::plane::{Plane, PlaneFlags};
    use empire_types::plane_chr::{PlaneChr, PlaneChrFlags};

    fn make_plane(effic: i8, mobil: i8) -> Plane {
        Plane { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0, plane_type: 9, // medium bomber
            effic, mobil, off: false, tech: 80,
            wing: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            range: 14, harden: 0, ship: -1, land: -1,
            flags: PlaneFlags::empty(), access: 0, theta: 0.0,
        }
    }

    fn medium_bomber_chr() -> PlaneChr {
        PlaneChr {
            name: "medium bomber", sname: "mb",
            lcm: 14, hcm: 5, mil: 3, bwork: 44, tech: 80, cost: 1000,
            acc: 45, load: 4, att: 0, def: 5, range: 14, fuel: 3, stealth: 0,
            flags: PlaneChrFlags::from_bits_truncate(
                PlaneChrFlags::BOMBER.bits() | PlaneChrFlags::TACTICAL.bits()
            ),
        }
    }

    #[test]
    fn capable_ok() {
        let plane = make_plane(100, 30);
        let chr = medium_bomber_chr();
        assert!(pln_capable(&plane, &chr));
    }

    #[test]
    fn not_capable_no_mobil() {
        let plane = make_plane(100, 0);
        let chr = medium_bomber_chr();
        assert!(!pln_capable(&plane, &chr));
    }

    #[test]
    fn not_capable_low_effic() {
        let plane = make_plane(PLANE_MIN_EFF - 1, 30);
        let chr = medium_bomber_chr();
        assert!(!pln_capable(&plane, &chr));
    }

    #[test]
    fn bomb_eff_full() {
        let plane = make_plane(100, 30);
        let chr = medium_bomber_chr(); // load = 4
        assert_eq!(pln_bomb_eff(&plane, &chr), 4.0);
    }

    #[test]
    fn bomb_eff_half_effic() {
        let plane = make_plane(50, 30);
        let chr = medium_bomber_chr(); // load = 4
        assert_eq!(pln_bomb_eff(&plane, &chr), 2.0);
    }

    #[test]
    fn improvised_bombing_is_small_and_capped() {
        let mut chr = medium_bomber_chr();
        chr.flags = PlaneChrFlags::FIGHTER;
        chr.load = 2;
        chr.tech = 400;
        let mut plane = make_plane(100, 30);
        plane.tech = 400;
        let base = pln_bomb_eff(&plane, &chr);
        assert!((base - 0.35).abs() < 1e-9, "{base}");
        plane.tech = 500;
        assert!(pln_bomb_eff(&plane, &chr) > base);
        // A tech-1000 cargo hauler still tops out below the weakest bomber.
        chr.load = 16;
        plane.tech = 1000;
        assert_eq!(pln_bomb_eff(&plane, &chr), IMPROVISED_LOAD_MAX);
        assert!(IMPROVISED_LOAD_MAX < 2.0);
    }

    #[test]
    fn intercept_eff_computed() {
        let plane = make_plane(100, 30);
        let chr = medium_bomber_chr(); // def = 5
        assert_eq!(pln_intercept_eff(&plane, &chr), 5);
    }

    #[test]
    fn sortie_cost_follows_4_4_1() {
        let mut plane = make_plane(100, 60);
        let chr = medium_bomber_chr(); // range 14, tech 80
        // 20 * 7 / 14 + 5 = 15 for a 7-sector flight
        assert_eq!(pln_mobcost(7, &plane, &chr, false), 15);
        // escorts pay half the distance part: 10 * 7 / 14 + 5 = 10
        assert_eq!(pln_mobcost(7, &plane, &chr, true), 10);
        pln_fly_cost(&mut plane, &chr, 14, false); // 25
        assert_eq!(plane.mobil, 35);
    }

    #[test]
    fn tech_stretches_range() {
        let mut plane = make_plane(100, 60);
        let chr = medium_bomber_chr();
        assert_eq!(pln_range_max(&plane, &chr), 14);
        plane.tech = 80 + 16; // +log2(16) = +4
        assert_eq!(pln_range_max(&plane, &chr), 18);
        plane.range = 10;
        assert_eq!(pln_range(&plane, &chr), 10);
    }

    #[test]
    fn needs_forty_percent_to_fly() {
        let chr = medium_bomber_chr();
        assert!(!pln_capable(&make_plane(39, 30), &chr));
        assert!(pln_capable(&make_plane(40, 30), &chr));
    }

    #[test]
    fn damage_reduces_plane_effic() {
        let mut plane = make_plane(100, 30);
        let destroyed = pln_damage(&mut plane, 50);
        assert!(!destroyed, "plane should survive 50 damage from 100%");
        assert!(plane.effic < 100, "effic should decrease");
    }

    #[test]
    fn pln_damage_returns_true_when_already_zero() {
        let mut plane = make_plane(0, 30);
        let destroyed = pln_damage(&mut plane, 0);
        assert!(destroyed, "plane with effic=0 reports destroyed");
    }

    fn make_plane_uw(uid: i32, wing: char) -> Plane {
        let mut p = make_plane(100, 30);
        p.uid = uid;
        p.wing = wing;
        p
    }

    #[test]
    fn spec_star_matches_any_wing_or_uid() {
        assert!(plane_spec_matches("*", &make_plane_uw(42, 'c')));
        assert!(plane_spec_matches("*", &make_plane_uw(0, ' ')));
    }

    #[test]
    fn spec_tilde_matches_only_null_wing() {
        assert!(plane_spec_matches("~", &make_plane_uw(1, ' ')));
        assert!(!plane_spec_matches("~", &make_plane_uw(1, 'c')));
    }

    #[test]
    fn spec_letter_matches_wing_not_uid() {
        let plane = make_plane_uw(5, 'c');
        assert!(plane_spec_matches("c", &plane));
        assert!(!plane_spec_matches("d", &plane));
        // A bare letter is a wing selector, never falls back to uid parsing.
        let other = make_plane_uw(99, ' ');
        assert!(!plane_spec_matches("c", &other));
    }

    #[test]
    fn spec_uid_and_range_and_list() {
        assert!(plane_spec_matches("5", &make_plane_uw(5, ' ')));
        assert!(!plane_spec_matches("5", &make_plane_uw(6, ' ')));
        assert!(plane_spec_matches("0-5", &make_plane_uw(3, ' ')));
        assert!(!plane_spec_matches("0-5", &make_plane_uw(6, ' ')));
        assert!(plane_spec_matches("2,14,23", &make_plane_uw(14, ' ')));
        assert!(!plane_spec_matches("2,14,23", &make_plane_uw(15, ' ')));
    }
}
