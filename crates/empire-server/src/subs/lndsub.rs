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
// Ported from: src/lib/subs/lndsub.c, src/lib/subs/landgun.c
// Known contributors to the original:
//    Thomas Ruschak, 1992
//    Ken Stevens, 1995
//    Steve McClure, 1998-2000
//    Markus Armbruster, 2006-2021

// Land unit combat subsystem — fire, damage, attack eligibility, and support.
// All functions are pure (no I/O, no DB).

use rand::Rng;
use empire_types::land::{LandUnit, LAND_MIN_EFF, LAND_MIN_FIRE_EFF};
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::sector::{MobType, Sector};
use empire_types::commodity::Item;
use crate::subs::tech::{effrange, tech_scaled_range, techfact};
use super::damage;

/// Eligibility to fire (artillery): effic above minimum, not loaded on a
/// ship or another unit, has a nonzero damage stat, and has guns/shells/
/// crew aboard. Mirrors `c_fire()`'s land-unit branch (minus the
/// auto-resupply-from-sector step, which empire5 doesn't model yet — a
/// unit with 0 shells on hand simply can't fire in v1).
pub fn lnd_can_fire(unit: &LandUnit, lchr: &LandChr) -> bool {
    unit.effic >= LAND_MIN_FIRE_EFF
        && unit.ship < 0
        && unit.carried_by_land < 0
        && lchr.dam != 0
        && unit.items.get(Item::Gun) > 0
        && unit.items.get(Item::Shell) > 0
        && unit.items.get(Item::Milit) >= 1
}

/// `lnd_fire_range()`: fractional firing range, `effrange(l_frg, tech)`,
/// with the type's range factor boosted for tech above its base tech.
/// Round it with `roundrange()` per shot, as the reference does.
pub fn lnd_fire_range(unit: &LandUnit, lchr: &LandChr) -> f64 {
    let frg = tech_scaled_range(lchr.frg, unit.tech as i32 - lchr.tech);
    effrange(frg as f64, unit.tech as f64)
}

/// `landunitgun()`: effic/100 * sum_{1..guns}(4 + roll(0..6)).
pub fn landunitgun_damage(effic: i8, guns: i32, rng: &mut impl Rng) -> i32 {
    if guns <= 0 { return 0; }
    let raw: i32 = (0..guns).map(|_| 4 + rng.gen_range(0..6)).sum();
    (raw * effic as i32) / 100
}

/// Fire one shot from `unit`, mutating its shell count. Guns fired are
/// capped by the unit-type's damage stat and guns carried; damage is
/// computed with the full gun count, then proportionally reduced (and
/// shell consumption capped) if fewer shells are on hand than the unit's
/// per-shot ammo requirement. Mirrors `lnd_fire()` in landgun.c exactly.
/// Caller checks `lnd_can_fire` first.
pub fn lnd_fire_shot(unit: &mut LandUnit, lchr: &LandChr, rng: &mut impl Rng) -> i32 {
    let guns = lchr.dam.min(unit.items.get(Item::Gun) as i32).max(0);
    if guns <= 0 { return 0; }

    let ammo = if lchr.ammo == 0 { 1 } else { lchr.ammo };
    let shells = unit.items.get(Item::Shell) as i32;
    if shells <= 0 { return 0; }

    let mut dam = landunitgun_damage(unit.effic, guns, rng) as f64;
    let shells_used = shells.min(ammo);
    if shells < ammo {
        dam *= shells as f64 / ammo as f64;
    }
    unit.items.add(Item::Shell, -(shells_used as i16));

    dam.round() as i32
}

/// Apply `dam` damage to `unit`.  Returns `true` if the unit is destroyed (effic <= 0).
///
/// Uses asymptotic PERCENT_DAMAGE then a plain `damage` call matching C's `land_damage`.
pub fn lnd_damage(unit: &mut LandUnit, dam: i32) -> bool {
    if dam <= 0 {
        return unit.effic <= 0;
    }
    let pct = damage::percent_damage(dam);
    let new_eff = damage::damage(unit.effic as i32, pct);
    unit.effic = new_eff as i8;
    unit.effic <= 0
}

/// Return true if the unit can participate in a ground attack:
///   - effic is above the minimum
///   - not aboard a ship
///   - not carried by another land unit
pub fn lnd_can_attack(unit: &LandUnit) -> bool {
    unit.effic >= LAND_MIN_EFF && unit.ship < 0 && unit.carried_by_land < 0
}

/// Return true if `unit` matches a land-unit-selector spec string. Shared
/// by march, attack, fire, and army so an army letter works as a selector
/// everywhere land units are chosen, matching 4.4.1's <UNIT/ARMY>
/// convention (mirrors `shpsub::ship_spec_matches` for fleets,
/// `plnsub::plane_spec_matches` for wings).
///
/// Accepted forms:
///   "*"        — every unit
///   "~"        — every unit with no army assigned (the "null army")
///   "c"        — every unit currently in army 'c' (any single letter)
///   "5"        — unit uid 5
///   "0-5"      — unit uids 0 through 5
///   "2,14,23"  — unit uids 2, 14, and 23 (comma list; ranges allowed too)
pub fn land_spec_matches(spec: &str, unit: &LandUnit) -> bool {
    let spec = spec.trim();
    if spec.is_empty() || spec == "*" {
        return true;
    }
    if spec == "~" {
        return unit.army == ' ' || unit.army == '\0';
    }
    if spec.len() == 1 {
        if let Some(c) = spec.chars().next() {
            if c.is_ascii_alphabetic() {
                return unit.army == c;
            }
        }
    }
    for part in spec.split(',') {
        let part = part.trim().trim_start_matches('#');
        if let Ok(n) = part.parse::<i32>() {
            if n == unit.uid {
                return true;
            }
            continue;
        }
        if let Some((lo, hi)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<i32>(), hi.trim().parse::<i32>()) {
                if unit.uid >= lo && unit.uid <= hi {
                    return true;
                }
            }
        }
    }
    false
}

/// Compute total defensive fire from a slice of land units (support fire).
///
/// Only units above `LAND_MIN_FIRE_EFF` with a nonzero damage stat and guns
/// aboard contribute. This is a non-random preview estimate (ground-combat
/// support callers don't have `&mut` access to consume ammo here) — kept
/// as a simple approximation since this function currently has no live
/// callers (ground-combat support fire is a separate, not-yet-built
/// feature); it is not the same code path as `lnd_fire_shot`.
///
/// `lchr_table`: the global LandChr table (use `LandChr::all()`).
pub fn lnd_support(units: &[LandUnit], lchr_table: &[LandChr]) -> i32 {
    units.iter().map(|u| {
        let idx = u.land_type as usize;
        match lchr_table.get(idx) {
            Some(lchr) if u.effic >= LAND_MIN_FIRE_EFF && lchr.dam != 0 => {
                let guns = lchr.dam.min(u.items.get(Item::Gun) as i32).max(0);
                (guns * u.effic as i32) / 100
            }
            _ => 0,
        }
    }).sum()
}

// ── Movement cost ─────────────────────────────────────────────────────────────

/// Crossing speed of a unit type at a given tech level.  Extra tech above the
/// type's build tech makes it faster, capped at 127.
/// ref: l_spd() and LND_SPD in src/lib/global/land.c
pub fn lnd_spd(lchr: &LandChr, tech: i16) -> f64 {
    let t = (tech as i32 - lchr.tech).max(0) as f64;
    (lchr.spd as f64 * (1.0 + (t.sqrt() / 100.0) * 2.1)).min(127.0)
}

/// Seconds-of-mobility per unit of terrain cost.  Faster units get a smaller
/// factor and so spend less mobility for the same ground.
/// ref: speed_factor() in src/lib/common/move.c
pub fn speed_factor(effspd: f64, tech: i16) -> f64 {
    if effspd <= 0.0 {
        // The reference divides by zero here; treat it as "cannot move".
        return f64::INFINITY;
    }
    480.0 / (effspd + techfact(effspd, tech as f64))
}

/// Scale a sector's terrain cost by how fast this unit travels.  Supply units
/// move at a fraction of their speed matching their efficiency.
/// ref: lnd_pathcost() in src/lib/subs/lndsub.c
pub fn lnd_pathcost(unit: &LandUnit, lchr: &LandChr, pathcost: f64) -> f64 {
    let mut effspd = lnd_spd(lchr, unit.tech);
    if lchr.flags.contains(LandChrFlags::SUPPLY) {
        effspd *= unit.effic as f64 * 0.01;
    }
    pathcost * 5.0 * speed_factor(effspd, unit.tech)
}

/// How a unit type travels: trains need rails, everything else marches.
/// ref: lnd_mobtype() in src/lib/subs/lndsub.c
pub fn lnd_mobtype(lchr: &LandChr) -> MobType {
    if lchr.flags.contains(LandChrFlags::TRAIN) {
        MobType::Rail
    } else {
        MobType::March
    }
}

/// Mobility a unit spends marching into `sect`, or -1.0 if it cannot enter
/// (sea, sanctuary, or a train with no rails).
/// ref: lnd_mobcost() in src/lib/subs/lndsub.c
pub fn lnd_mobcost(unit: &LandUnit, lchr: &LandChr, sect: &Sector) -> f64 {
    let cost = sect.mcost(lnd_mobtype(lchr));
    if cost < 0.0 {
        return -1.0;
    }
    lnd_pathcost(unit, lchr, cost)
}

/// Move everything a carrier holds to (`x`, `y`): land units aboard a
/// ship (`ship_uid`) or riding a land unit (`land_uid`), and the planes
/// on those units, one level down.  Called after a ship sails or a unit
/// marches.  Returns error text, if any.
pub async fn carry_cargo_units(
    db: &empire_db::Db,
    ship_uid: Option<i32>,
    land_uid: Option<i32>,
    x: empire_types::Coord,
    y: empire_types::Coord,
) -> String {
    use empire_db::{land_units, planes};
    let mut err = String::new();
    let Ok(units) = land_units::get_all(db).await else { return err };
    let Ok(all_planes) = planes::get_all(db).await else { return err };
    let riders: Vec<LandUnit> = units
        .into_iter()
        .filter(|u| u.own != 0
            && (ship_uid.is_some_and(|s| u.ship == s)
                || land_uid.is_some_and(|l| u.carried_by_land == l)))
        .collect();
    for mut u in riders {
        u.x = x;
        u.y = y;
        if let Err(e) = land_units::put(db, &u).await {
            err.push_str(&format!("1 Unit #{}: save error: {e}\n", u.uid));
        }
        for p in all_planes.iter().filter(|p| p.own != 0 && p.land == u.uid) {
            let mut p = p.clone();
            p.x = x;
            p.y = y;
            let _ = planes::put(db, &p).await;
        }
    }
    // Planes riding the carrier unit itself.
    if let Some(l) = land_uid {
        for p in all_planes.iter().filter(|p| p.own != 0 && p.land == l) {
            let mut p = p.clone();
            p.x = x;
            p.y = y;
            let _ = planes::put(db, &p).await;
        }
    }
    err
}

/// Chance a land unit hits one of `mines` land mines.  ref: DMINE_LHITCHANCE
pub fn dmine_lhitchance(mines: i32) -> f64 {
    mines as f64 / (mines as f64 + 35.0)
}

/// What happened to a unit entering a land sector.
#[derive(Debug, Default)]
pub struct LandMineOutcome {
    pub log: Vec<String>,
    /// The unit hit a mine (the march stops).
    pub hit: bool,
    /// Damage rolled (before vulnerability and fortification).
    pub damage: i32,
    /// The sector changed (mines swept or shells gained).
    pub sect_changed: bool,
}

/// A unit has marched into land sector `sect`.  Unless its owner is
/// allied with the sector's old owner, an engineer sweeps first (2 tries
/// per shell it can carry, each at half its attack value, at a cost of
/// mobility), swept mines becoming shells; then the unit may hit one of
/// what's left (engineers are three times less likely to, and take half
/// damage).  Damage is applied here.
/// ref: lnd_sweep(), lnd_check_one_mines(), lnd_hit_mine()
pub fn lnd_sweep_and_check_mines(
    unit: &mut LandUnit,
    lchr: &LandChr,
    sect: &mut Sector,
    allied_with_old_owner: bool,
    land_mob_max: f64,
    rng: &mut impl Rng,
) -> LandMineOutcome {
    let mut o = LandMineOutcome::default();
    if allied_with_old_owner || sect.sector_type == empire_types::sector::SectorType::Sea {
        return o;
    }
    let eng = lchr.flags.contains(LandChrFlags::ENGINEER);
    if eng {
        let cost = lnd_pathcost(unit, lchr, 0.2);
        unit.mobil = (unit.mobil as f64 - cost).max(-127.0) as i8;
        unit.harden = 0;
        let max = lchr.cargo_cap(Item::Shell);
        let mut lshells = unit.items.get(Item::Shell);
        let mut sshells = sect.items.get(Item::Shell);
        let mut first = true;
        let mut m = 0;
        while sect.mines > 0 && m < max as i32 * 2 {
            m += 1;
            if rng.gen_bool((0.5 * lchr.att as f64).clamp(0.0, 1.0)) {
                if first {
                    o.log.push("Approaching minefield...".to_string());
                    first = false;
                }
                o.log.push("Sweep...".to_string());
                sect.mines -= 1;
                if lshells < max {
                    lshells += 1;
                } else if sshells < 9999 {
                    sshells += 1;
                }
                o.sect_changed = true;
            }
        }
        unit.items.set(Item::Shell, lshells);
        sect.items.set(Item::Shell, sshells);
    }
    let mines = sect.mines as i32;
    if mines > 0 {
        let chance = dmine_lhitchance(mines) / if eng { 3.0 } else { 1.0 };
        if rng.gen_bool(chance) {
            o.log.push("Blammo! Landmines detected!".to_string());
            let mut m = 10 + rng.gen_range(1..=20);
            if eng {
                m /= 2;
            }
            damage::land_damage_combat(
                unit, m, land_mob_max, lchr.vul,
                lchr.flags.contains(LandChrFlags::SPY), 1.0,
            );
            sect.mines -= 1;
            o.hit = true;
            o.damage = m;
            o.sect_changed = true;
        }
    }
    o
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use empire_types::land::LandUnit;
    use empire_types::land_chr::{LandChr, LandChrFlags};
    use empire_types::commodity::Inventory;
    use empire_types::ship::RetreatFlags;

    fn make_unit(effic: i8, land_type: i8) -> LandUnit {
        LandUnit { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0, land_type,
            effic, mobil: 60, off: false, tech: 50,
            army: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            ship: -1, harden: 0, retreat: 50,
            retreat_flags: RetreatFlags::empty(), retreat_path: String::new(),
            scar: 0, items: Inventory::zero(),
            pstage: 0, ptime: 0, carried_by_land: -1, access: 0,
        }
    }

    fn artillery_chr() -> LandChr {
        LandChr {
            name: "artillery", sname: "art",
            lcm: 20, hcm: 10, bwork: 60, tech: 35, cost: 800,
            att: 0.1, def: 0.4, vul: 70, spd: 18, vis: 20, spy: 1, rad: 0,
            frg: 8, acc: 50, dam: 5, ammo: 2, aaf: 1,
            nxlight: 0, nland: 0,
            flags: LandChrFlags::LIGHT,
        }
    }

    #[test]
    fn cannot_fire_below_min_eff() {
        let mut unit = make_unit(LAND_MIN_FIRE_EFF - 1, 11);
        unit.items.set(Item::Gun, 5);
        unit.items.set(Item::Shell, 5);
        unit.items.set(Item::Milit, 5);
        assert!(!lnd_can_fire(&unit, &artillery_chr()));
    }

    #[test]
    fn cannot_fire_without_ammo() {
        let mut unit = make_unit(100, 11);
        unit.items.set(Item::Gun, 5);
        unit.items.set(Item::Milit, 5);
        assert!(!lnd_can_fire(&unit, &artillery_chr()), "no shells yet");
        unit.items.set(Item::Shell, 5);
        assert!(lnd_can_fire(&unit, &artillery_chr()));
    }

    #[test]
    fn gun_range_scales_with_tech() {
        let low = make_unit(100, 11);
        let mut high = make_unit(100, 11);
        high.tech = 300;
        let chr = artillery_chr();
        assert!(lnd_fire_range(&high, &chr) > lnd_fire_range(&low, &chr));
    }

    #[test]
    fn artillery_range_is_half_its_frg_factor() {
        // 4.4.1 effrange(): techfact(tech, frg / 2), not techfact(tech, frg).
        let mut unit = make_unit(100, 11);
        let chr = artillery_chr();
        unit.tech = chr.tech as i16;
        let want = (chr.frg as f64 / 2.0) * (50.0 + chr.tech as f64) / (200.0 + chr.tech as f64);
        assert!((lnd_fire_range(&unit, &chr) - want).abs() < 1e-9);
    }

    #[test]
    fn fire_shot_full_ammo_uses_full_guns() {
        let mut unit = make_unit(100, 11);
        unit.items.set(Item::Gun, 5);
        unit.items.set(Item::Shell, 10);
        let chr = artillery_chr(); // dam=5, ammo=2
        let mut rng = StdRng::seed_from_u64(5);
        let dam = lnd_fire_shot(&mut unit, &chr, &mut rng);
        assert!(dam > 0);
        assert_eq!(unit.items.get(Item::Shell), 8, "ammo=2 consumed");
    }

    #[test]
    fn fire_shot_scales_down_when_short_on_shells() {
        let mut full_ammo_unit = make_unit(100, 11);
        full_ammo_unit.items.set(Item::Gun, 5);
        full_ammo_unit.items.set(Item::Shell, 10);
        let mut short_unit = make_unit(100, 11);
        short_unit.items.set(Item::Gun, 5);
        short_unit.items.set(Item::Shell, 1); // ammo=2, only 1 on hand
        let chr = artillery_chr();

        let mut rng1 = StdRng::seed_from_u64(9);
        let full_dam = lnd_fire_shot(&mut full_ammo_unit, &chr, &mut rng1);
        let mut rng2 = StdRng::seed_from_u64(9);
        let short_dam = lnd_fire_shot(&mut short_unit, &chr, &mut rng2);

        assert!(short_dam < full_dam, "shell shortage should scale damage down");
        assert_eq!(short_unit.items.get(Item::Shell), 0, "only the 1 available shell consumed");
    }

    #[test]
    fn fire_shot_zero_when_no_shells() {
        let mut unit = make_unit(100, 11);
        unit.items.set(Item::Gun, 5);
        let chr = artillery_chr();
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(lnd_fire_shot(&mut unit, &chr, &mut rng), 0);
    }

    #[test]
    fn damage_reduces_unit_effic() {
        let mut unit = make_unit(100, 11);
        let destroyed = lnd_damage(&mut unit, 50);
        assert!(!destroyed, "unit should survive 50 damage from 100% effic");
        assert!(unit.effic < 100, "effic should decrease");
    }

    #[test]
    fn lnd_damage_return_true_when_zero() {
        let mut unit = make_unit(0, 11);
        let destroyed = lnd_damage(&mut unit, 0);
        assert!(destroyed, "unit with effic=0 should report destroyed");
    }

    #[test]
    fn can_attack_healthy_unit() {
        let unit = make_unit(100, 11);
        assert!(lnd_can_attack(&unit));
    }

    #[test]
    fn cannot_attack_on_ship() {
        let mut unit = make_unit(100, 11);
        unit.ship = 0;
        assert!(!lnd_can_attack(&unit));
    }

    #[test]
    fn cannot_attack_below_min_eff() {
        let unit = make_unit(LAND_MIN_EFF - 1, 11);
        assert!(!lnd_can_attack(&unit));
    }

    #[test]
    fn support_sums_fire() {
        let mut u1 = make_unit(100, 11);
        u1.items.set(Item::Gun, 5);
        let mut u2 = make_unit(100, 11);
        u2.items.set(Item::Gun, 5);
        let total = lnd_support(&[u1, u2], LandChr::all());
        assert_eq!(total, 10); // dam=5 capped by gun=5, *2 units
    }

    fn make_unit_ua(uid: i32, army: char) -> LandUnit {
        let mut u = make_unit(100, 11);
        u.uid = uid;
        u.army = army;
        u
    }

    #[test]
    fn land_spec_star_matches_any_army_or_uid() {
        assert!(land_spec_matches("*", &make_unit_ua(42, 'c')));
        assert!(land_spec_matches("*", &make_unit_ua(0, ' ')));
    }

    #[test]
    fn land_spec_tilde_matches_only_null_army() {
        assert!(land_spec_matches("~", &make_unit_ua(1, ' ')));
        assert!(!land_spec_matches("~", &make_unit_ua(1, 'c')));
    }

    #[test]
    fn land_spec_letter_matches_army_not_uid() {
        let unit = make_unit_ua(5, 'c');
        assert!(land_spec_matches("c", &unit));
        assert!(!land_spec_matches("d", &unit));
        let other = make_unit_ua(99, ' ');
        assert!(!land_spec_matches("c", &other));
    }

    #[test]
    fn land_spec_uid_and_range_and_list() {
        assert!(land_spec_matches("5", &make_unit_ua(5, ' ')));
        assert!(!land_spec_matches("5", &make_unit_ua(6, ' ')));
        assert!(land_spec_matches("0-5", &make_unit_ua(3, ' ')));
        assert!(!land_spec_matches("0-5", &make_unit_ua(6, ' ')));
        assert!(land_spec_matches("2,14,23", &make_unit_ua(14, ' ')));
        assert!(!land_spec_matches("2,14,23", &make_unit_ua(15, ' ')));
    }

    // ── Movement cost ─────────────────────────────────────────────────────

    use empire_types::sector::{DistEntry, SectorType};

    fn chr(spd: i32, flags: LandChrFlags) -> LandChr {
        LandChr {
            name: "test", sname: "tst",
            lcm: 10, hcm: 5, bwork: 40, tech: 30, cost: 500,
            att: 1.0, def: 0.5, vul: 80, spd, vis: 10, spy: 0, rad: 0,
            frg: 0, acc: 0, dam: 0, ammo: 0, aaf: 0,
            nxlight: 0, nland: 0, flags,
        }
    }

    /// A city sector at full efficiency, with the requested road quality.
    fn ground(road: u8) -> Sector {
        Sector { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0,
            sector_type: SectorType::Capital, effic: 100, mobil: 50,
            off: false, loyal: 0, road, rail: 0, defense: 0,
            terr: [0; 4], dterr: 0, dist_x: 0, dist_y: 0,
            avail: 0, flags: 0, elev: 0, work: 100, coastal: false,
            new_type: SectorType::Capital, min: 0, gmin: 0,
            fertil: 0, oil: 0, uran: 0, old_own: 1, che: 0, che_target: 0,
            items: Inventory::zero(), del: [DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        }
    }

    #[test]
    fn faster_units_pay_less_for_the_same_ground() {
        let unit = make_unit(100, 0);
        let sect = ground(0);
        let slow = lnd_mobcost(&unit, &chr(16, LandChrFlags::empty()), &sect);
        let fast = lnd_mobcost(&unit, &chr(32, LandChrFlags::empty()), &sect);
        assert!(slow > fast && fast > 0.0, "slow={slow} fast={fast}");
    }

    #[test]
    fn tech_above_build_tech_speeds_a_unit_up() {
        let c = chr(32, LandChrFlags::empty()); // build tech 30
        assert!(lnd_spd(&c, 100) > lnd_spd(&c, 30));
        // Below the build tech there is no bonus at all.
        assert_eq!(lnd_spd(&c, 10), lnd_spd(&c, 30));
    }

    #[test]
    fn roads_cut_what_a_marcher_pays() {
        let unit = make_unit(100, 0);
        let c = chr(32, LandChrFlags::empty());
        let bare = lnd_mobcost(&unit, &c, &ground(0));
        let paved = lnd_mobcost(&unit, &c, &ground(100));
        assert!(paved < bare, "bare={bare} paved={paved}");
    }

    #[test]
    fn impassable_ground_costs_minus_one() {
        let mut sect = ground(0);
        sect.sector_type = SectorType::Sea;
        sect.new_type = SectorType::Sea;
        let unit = make_unit(100, 0);
        assert_eq!(lnd_mobcost(&unit, &chr(32, LandChrFlags::empty()), &sect), -1.0);
    }

    #[test]
    fn trains_need_rails_and_get_the_rail_discount() {
        let train = chr(32, LandChrFlags::TRAIN);
        assert_eq!(lnd_mobtype(&train), MobType::Rail);
        let unit = make_unit(100, 0);

        // No rails: a train cannot move at all.
        assert_eq!(lnd_mobcost(&unit, &train, &ground(0)), -1.0);

        // With rails it beats a marcher over the same ground.
        let mut railed = ground(0);
        railed.rail = 100;
        let by_train = lnd_mobcost(&unit, &train, &railed);
        let on_foot = lnd_mobcost(&unit, &chr(32, LandChrFlags::empty()), &railed);
        assert!(by_train > 0.0 && by_train < on_foot, "train={by_train} march={on_foot}");
    }

    #[test]
    fn supply_units_move_slower_when_battered() {
        let supply = chr(32, LandChrFlags::SUPPLY);
        let fit = make_unit(100, 0);
        let battered = make_unit(20, 0);
        let sect = ground(0);
        assert!(lnd_mobcost(&battered, &supply, &sect) > lnd_mobcost(&fit, &supply, &sect));
    }

    #[test]
    fn zero_speed_unit_cannot_move() {
        let unit = make_unit(100, 0);
        assert!(lnd_mobcost(&unit, &chr(0, LandChrFlags::empty()), &ground(0)).is_infinite());
    }

    #[test]
    fn land_mines_hit_about_half_the_time_at_35() {
        use rand::SeedableRng;
        let lchr = LandChr::for_type(18).unwrap(); // hvy armor
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let mut hits = 0;
        for _ in 0..200 {
            let mut u = make_unit(100, 18);
            let mut s = ground(0);
            s.mines = 35;
            let o = lnd_sweep_and_check_mines(&mut u, lchr, &mut s, false, 127.0, &mut rng);
            if o.hit {
                hits += 1;
                assert!(u.effic < 100);
                assert_eq!(s.mines, 34);
            }
        }
        assert!((70..130).contains(&hits), "{hits}");
        // Allied (or own) mines never go off.
        let mut u = make_unit(100, 18);
        let mut s = ground(0);
        s.mines = 1000;
        assert!(!lnd_sweep_and_check_mines(&mut u, lchr, &mut s, true, 127.0, &mut rng).hit);
    }
}
