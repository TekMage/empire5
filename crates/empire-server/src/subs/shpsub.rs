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
// Ported from: src/lib/subs/shpsub.c, src/lib/subs/landgun.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Ken Stevens, 1995
//    Steve McClure, 1996-2000
//    Markus Armbruster, 2006-2021

// Ship combat subsystem — gunnery, torpedoes, range, and damage helpers.
// All functions are pure (no I/O, no DB); callers persist mutated objects.

use rand::Rng;
use empire_types::ship::Ship;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};
use empire_types::commodity::Item;
use crate::subs::tech::{effrange, tech_scaled_range};

/// Ship speed at its tech: extra tech over the type's raises it by
/// log base 35.  ref: m_speed() / SHP_SPD in src/lib/global/ship.c
pub fn shp_speed(mchr: &ShipChr, tech: i16) -> f64 {
    let t = (tech as i32 - mchr.tech).max(0) as f64;
    let b = mchr.speed as f64;
    if t == 0.0 {
        return b;
    }
    let l = t.ln() / 35f64.ln();
    b * if l < 1.0 { 1.0 } else { l }
}

/// Mobility a ship spends per sector moved.  ref: shp_mobcost()
pub fn shp_mobcost(ship: &Ship, mchr: &ShipChr) -> f64 {
    crate::subs::lndsub::speed_factor(
        ship.effic as f64 * 0.01 * shp_speed(mchr, ship.tech),
        ship.tech,
    )
}

/// Guns a ship can fire this shot, before checking ammo on hand: the ship
/// type's gun limit, the guns actually carried, and half the crew (rounded
/// up), whichever is smallest. Mirrors `shp_usable_guns()`/`shp_fire()`'s
/// first clamp in landgun.c.
pub fn shp_guns_fired(mil: i32, item_gun: i32, glim: i32) -> i32 {
    glim.min(item_gun).min((mil + 1) / 2).max(0)
}

/// Shells needed to fire `guns` guns: `(guns+1)/2`.
pub fn shp_shells_needed(guns: i32) -> i32 {
    if guns <= 0 { 0 } else { (guns + 1) / 2 }
}

/// Re-clamp `guns` to however many shells are actually on hand (2 guns per
/// shell). Mirrors `shp_fire()`'s second clamp, applied after the first.
pub fn shp_guns_after_ammo(guns: i32, shells_available: i32) -> i32 {
    guns.min(shells_available * 2).max(0)
}

/// Eligibility to fire deck guns: effic>=60, has a gun limit, has guns and
/// shells aboard, has at least one crew. Mirrors `c_fire()`'s ship branch.
pub fn shp_can_fire(ship: &Ship, mchr: &ShipChr) -> bool {
    ship.effic >= 60
        && mchr.glim != 0
        && ship.items.get(Item::Gun) > 0
        && ship.items.get(Item::Shell) > 0
        && ship.items.get(Item::Milit) >= 1
}

/// Drop depth charges on a submarine: a DCH ship at >= 60% with crew and
/// guns drops up to two shells.  Returns damage, or None if it can't.
/// ref: shp_dchrg() in landgun.c
pub fn shp_dchrg(ship: &mut Ship, mchr: &ShipChr, rng: &mut impl Rng) -> Option<i32> {
    if ship.effic < 60 || !mchr.flags.contains(ShipChrFlags::DCH) {
        return None;
    }
    if ship.items.get(Item::Milit) == 0 || ship.items.get(Item::Gun) == 0 {
        return None;
    }
    let dchrgs = ship.items.get(Item::Shell).min(2);
    if dchrgs == 0 {
        return None;
    }
    ship.items.add(Item::Shell, -dchrgs);
    Some(seagun_damage(ship.effic, 2 * dchrgs as i32 - 1, rng))
}

/// Eligibility to fire torpedoes: TORP capability, guns+shells+crew aboard,
/// effic>=60, mobility remaining. Mirrors `shp_torp()`'s gate.
pub fn shp_can_torp(ship: &Ship, mchr: &ShipChr) -> bool {
    mchr.flags.contains(ShipChrFlags::TORP)
        && ship.items.get(Item::Gun) > 0
        && ship.items.get(Item::Shell) >= 3
        && ship.items.get(Item::Milit) >= 1
        && ship.effic >= 60
        && ship.mobil > 0
}

/// `seagun()`: effic/100 * sum_{1..guns}(9 + roll(0..6)).
pub fn seagun_damage(effic: i8, guns: i32, rng: &mut impl Rng) -> i32 {
    if guns <= 0 { return 0; }
    let raw: i32 = (0..guns).map(|_| 9 + rng.gen_range(0..6)).sum();
    (raw * effic as i32) / 100
}

/// `shp_frnge()`: the type's range factor, boosted for tech above the
/// type's base tech.
fn shp_frnge(ship: &Ship, mchr: &ShipChr) -> i32 {
    tech_scaled_range(mchr.frnge, ship.tech as i32 - mchr.tech)
}

/// `shp_fire_range()`: fractional gun range, `effrange(frnge, tech)`.
/// Round it with `roundrange()` per shot, as the reference does.
pub fn shp_fire_range(ship: &Ship, mchr: &ShipChr) -> f64 {
    effrange(shp_frnge(ship, mchr) as f64, ship.tech as f64)
}

/// `torprange()`: fractional torpedo range, `effrange(frnge*2) * effic/100`.
pub fn shp_torprange(ship: &Ship, mchr: &ShipChr) -> f64 {
    effrange(shp_frnge(ship, mchr) as f64 * 2.0, ship.tech as f64) * ship.effic as f64 / 100.0
}

/// Torpedo range rounded down.
pub fn shp_torp_range(ship: &Ship, mchr: &ShipChr) -> i32 {
    shp_torprange(ship, mchr) as i32
}

/// Torpedo damage roll (rolled unconditionally by the caller; only applied
/// on a hit): `40 + roll(0..40) + roll(0..40)`.
pub fn torpedo_damage_roll(rng: &mut impl Rng) -> i32 {
    40 + rng.gen_range(0..40) + rng.gen_range(0..40)
}

/// Torpedo hit chance. `visibility` is the *firing* ship's own visibility
/// stat (a stealthy attacker gets a better shot, not a harder-to-hit
/// target) — confirmed against `shp_torp_hitchance()`, which takes the
/// firer, not the victim.
pub fn torpedo_hit_chance(range: i32, visibility: i32) -> f64 {
    let base = 0.9 / (range as f64 + 1.0);
    let vis_bonus = if visibility < 6 { (5 - visibility) as f64 * 0.03 } else { 0.0 };
    base + vis_bonus
}

/// Apply `dam` damage to `ship`, adjusted for armor.  Returns `true` if the
/// ship is sunk (effic <= 0).  Delegates to `damage::ship_damage_armored`.
pub fn shp_damage(ship: &mut Ship, dam: i32, armor_pct: i32) -> bool {
    if dam > 0 {
        super::damage::ship_damage_armored(ship, dam, armor_pct, 1.0);
    }
    ship.effic <= 0
}

/// How visible `ship` is to other nations' lookouts/sonar: a hull built above
/// its type's base tech requirement gets progressively stealthier. Mirrors
/// `shp_visib()`/`m_visib()`/`SHP_VIS(b,t) = b*(1-sqrt(t)/50)` in
/// src/lib/global/ship.c, where `t = max(0, ship.tech - mchr.tech)`.
pub fn shp_visib(ship: &Ship, mchr: &ShipChr) -> f64 {
    let tech_above = (ship.tech as f64 - mchr.tech as f64).max(0.0);
    mchr.visib as f64 * (1.0 - tech_above.sqrt() / 50.0)
}

/// Return true if the ship is still afloat (effic > 0).
pub fn shp_is_afloat(ship: &Ship) -> bool {
    ship.effic > 0
}

/// Return true if `ship` matches a ship-selector spec string. Shared by
/// navigate, fire, torpedo, tend, and fleetadd so a fleet letter works as a
/// selector everywhere ships are chosen, matching 4.4.1's <SHIP/FLEET>
/// convention (mirrors `plnsub::plane_spec_matches` for wings).
///
/// Accepted forms:
///   "*"        — every ship
///   "~"        — every ship with no fleet assigned (the "null fleet")
///   "c"        — every ship currently in fleet 'c' (any single letter)
///   "5"        — ship uid 5
///   "0-5"      — ship uids 0 through 5
///   "2,14,23"  — ship uids 2, 14, and 23 (comma list; ranges allowed too)
pub fn ship_spec_matches(spec: &str, ship: &Ship) -> bool {
    let spec = spec.trim();
    if spec.is_empty() || spec == "*" {
        return true;
    }
    if spec == "~" {
        return ship.fleet == ' ' || ship.fleet == '\0';
    }
    if spec.len() == 1 {
        if let Some(c) = spec.chars().next() {
            if c.is_ascii_alphabetic() {
                return ship.fleet == c;
            }
        }
    }
    for part in spec.split(',') {
        let part = part.trim().trim_start_matches('#');
        if let Ok(n) = part.parse::<i32>() {
            if n == ship.uid {
                return true;
            }
            continue;
        }
        if let Some((lo, hi)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo.trim().parse::<i32>(), hi.trim().parse::<i32>()) {
                if ship.uid >= lo && ship.uid <= hi {
                    return true;
                }
            }
        }
    }
    false
}

/// `shp_fire()`: fire deck guns once -- limited by gun limit, guns carried,
/// crew and shells -- spending the shells. Returns the damage, or None if
/// nothing could fire. Costs no mobility: `fire` charges that to the
/// shooter itself, never to a ship shooting back.
pub fn shp_fire(s: &mut Ship, mchr: &ShipChr, rng: &mut impl Rng) -> Option<i32> {
    if !shp_can_fire(s, mchr) { return None; }
    let guns = shp_guns_fired(s.items.get(Item::Milit) as i32, s.items.get(Item::Gun) as i32, mchr.glim);
    let guns = shp_guns_after_ammo(guns, s.items.get(Item::Shell) as i32);
    if guns <= 0 { return None; }
    s.items.add(Item::Shell, -(shp_shells_needed(guns) as i16));
    Some(seagun_damage(s.effic, guns, rng))
}

/// Result of one ship-vs-ship torpedo shot.
pub struct TorpResult {
    pub hit: bool,
    pub damage: i32,
    pub target_sunk: bool,
}

/// One ship-vs-ship torpedo shot: deducts 3 shells and mobility from
/// `attacker` unconditionally, rolls damage and hit chance, applies damage
/// to `defender` only on a hit. Caller has already checked eligibility
/// (`shp_can_torp`) and range. A second call with roles reversed implements
/// counter-fire — no recursion.
pub fn shp_torp_at_ship(
    attacker: &mut Ship,
    att_mchr: &ShipChr,
    defender: &mut Ship,
    def_mchr: &ShipChr,
    dist: i32,
    rng: &mut impl Rng,
) -> TorpResult {
    attacker.items.add(Item::Shell, -3);
    // v1 simplification: flat mobility cost (no generic ship move-cost
    // formula exists yet in empire5 to derive "half of").
    attacker.mobil = (attacker.mobil as i32 - 10).max(-100) as i8;

    let dam_roll = torpedo_damage_roll(rng);
    let hit_chance = torpedo_hit_chance(dist, att_mchr.visib);
    let hit = rng.gen::<f64>() < hit_chance;

    if !hit {
        return TorpResult { hit: false, damage: 0, target_sunk: false };
    }

    let sunk = shp_damage(defender, dam_roll, def_mchr.armor);
    TorpResult { hit: true, damage: dam_roll, target_sunk: sunk }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Most mines a sector can hold.  ref: MINES_MAX
pub const MINES_MAX: i32 = 32767;

/// Chance a ship hits one of `mines` sea mines.  ref: DMINE_HITCHANCE
pub fn dmine_hitchance(mines: i32) -> f64 {
    mines as f64 / (mines as f64 + 20.0)
}

/// What happened to a ship entering a sea sector.
#[derive(Debug, Default)]
pub struct MineOutcome {
    pub log: Vec<String>,
    /// The ship hit a mine (movement stops).
    pub hit: bool,
    /// Damage dealt (before armor).
    pub damage: i32,
    /// The sector's mine count changed.
    pub sect_changed: bool,
}

/// A ship has entered sea sector `sect`: a minesweeper sweeps first (up
/// to five tries at 66% each, each swept mine becoming a shell aboard,
/// up to its hold), then the ship may hit one of what's left.
/// ref: shp_sweep(), shp_check_one_mines(), shp_hit_mine()
pub fn shp_sweep_and_check_mines(
    ship: &mut Ship,
    mchr: &ShipChr,
    sect_mines: &mut i16,
    rng: &mut impl Rng,
) -> MineOutcome {
    let mut o = MineOutcome::default();
    let mut mines = *sect_mines as i32;
    if mines <= 0 {
        return o;
    }
    if mchr.flags.contains(ShipChrFlags::MINE_SWEEP) {
        let max = mchr.cargo_cap(Item::Shell);
        let mut shells = ship.items.get(Item::Shell);
        let mut first = true;
        for _ in 0..5 {
            if mines <= 0 {
                break;
            }
            if rng.gen_bool(0.66) {
                if first {
                    o.log.push("Approaching minefield...".to_string());
                    first = false;
                }
                o.log.push("Sweep...".to_string());
                mines -= 1;
                shells = (shells + 1).min(max);
                o.sect_changed = true;
            }
        }
        ship.items.set(Item::Shell, shells);
    }
    if mines > 0 && rng.gen_bool(dmine_hitchance(mines)) {
        o.log.push("Kawhomp! Mine detected!".to_string());
        let mut m = 21.0 + rng.gen_range(1..=21) as f64;
        if mchr.flags.contains(ShipChrFlags::MINE_SWEEP) {
            m /= 2.0;
        }
        let dam = m.round() as i32;
        shp_damage(ship, dam, mchr.armor);
        mines -= 1;
        o.hit = true;
        o.damage = dam;
        o.sect_changed = true;
    }
    *sect_mines = mines as i16;
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use empire_types::ship::{Ship, RetreatFlags};
    use empire_types::ship_chr::{ShipChr, ShipChrFlags};
    use empire_types::commodity::Inventory;

    fn make_ship(effic: i8, tech: i16) -> Ship {
        Ship { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0, ship_type: 13, // battleship
            effic, mobil: 60, off: false, tech,
            fleet: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            items: Inventory::zero(), pstage: 0, ptime: 0, access: 0,
            name: "USS Test".into(),
            orig_x: 0, orig_y: 0, orig_own: 1,
            retreat_flags: RetreatFlags::empty(), retreat_path: String::new(),
        }
    }

    fn battleship_chr() -> ShipChr {
        ShipChr {
            name: "battleship", sname: "bb",
            lcm: 50, hcm: 70, bwork: 210, tech: 45, cost: 1800,
            armor: 95, speed: 25, visib: 35, vrnge: 6, frnge: 10, glim: 7,
            nxlight: 1, nchoppers: 0, nplanes: 0, nland: 2,
            flags: ShipChrFlags::empty(),
        }
    }

    fn submarine_chr() -> ShipChr {
        ShipChr {
            name: "submarine", sname: "sb",
            lcm: 30, hcm: 30, bwork: 110, tech: 60, cost: 650,
            armor: 25, speed: 20, visib: 5, vrnge: 4, frnge: 3, glim: 3,
            nxlight: 0, nchoppers: 0, nplanes: 0, nland: 0,
            flags: ShipChrFlags::TORP.union(ShipChrFlags::SUBMARINE),
        }
    }

    #[test]
    fn guns_fired_limited_by_crew() {
        // mil=3 -> (3+1)/2=2, glim=7, item_gun=7 -> min is 2
        assert_eq!(shp_guns_fired(3, 7, 7), 2);
    }

    #[test]
    fn guns_fired_limited_by_glim() {
        assert_eq!(shp_guns_fired(100, 7, 3), 3);
    }

    #[test]
    fn guns_fired_zero_glim() {
        assert_eq!(shp_guns_fired(100, 7, 0), 0);
    }

    #[test]
    fn shells_needed_rounds_up() {
        assert_eq!(shp_shells_needed(1), 1);
        assert_eq!(shp_shells_needed(2), 1);
        assert_eq!(shp_shells_needed(3), 2);
        assert_eq!(shp_shells_needed(0), 0);
    }

    #[test]
    fn guns_after_ammo_clamps_down() {
        // 5 guns wanted, but only 1 shell on hand -> 2 guns worth of ammo
        assert_eq!(shp_guns_after_ammo(5, 1), 2);
        assert_eq!(shp_guns_after_ammo(5, 10), 5);
    }

    #[test]
    fn can_fire_requires_effic_60() {
        let mut ship = make_ship(59, 100);
        ship.items.set(Item::Gun, 5);
        ship.items.set(Item::Shell, 5);
        ship.items.set(Item::Milit, 5);
        assert!(!shp_can_fire(&ship, &battleship_chr()));
        ship.effic = 60;
        assert!(shp_can_fire(&ship, &battleship_chr()));
    }

    #[test]
    fn can_fire_requires_ammo_and_crew() {
        let mut ship = make_ship(100, 100);
        ship.items.set(Item::Milit, 5);
        assert!(!shp_can_fire(&ship, &battleship_chr()), "no guns/shells yet");
        ship.items.set(Item::Gun, 5);
        assert!(!shp_can_fire(&ship, &battleship_chr()), "still no shells");
        ship.items.set(Item::Shell, 5);
        assert!(shp_can_fire(&ship, &battleship_chr()));
    }

    #[test]
    fn can_torp_requires_torp_flag() {
        let mut ship = make_ship(100, 100);
        ship.items.set(Item::Gun, 5);
        ship.items.set(Item::Shell, 5);
        ship.items.set(Item::Milit, 5);
        assert!(!shp_can_torp(&ship, &battleship_chr()), "battleship has no TORP flag");
        assert!(shp_can_torp(&ship, &submarine_chr()));
    }

    #[test]
    fn can_torp_requires_three_shells() {
        let mut ship = make_ship(100, 100);
        ship.items.set(Item::Gun, 5);
        ship.items.set(Item::Shell, 2);
        ship.items.set(Item::Milit, 5);
        assert!(!shp_can_torp(&ship, &submarine_chr()));
    }

    #[test]
    fn seagun_damage_scales_with_effic() {
        let mut rng = StdRng::seed_from_u64(1);
        let full = seagun_damage(100, 3, &mut rng);
        let mut rng2 = StdRng::seed_from_u64(1);
        let half = seagun_damage(50, 3, &mut rng2);
        assert_eq!(half, full / 2);
    }

    #[test]
    fn seagun_damage_zero_guns() {
        let mut rng = StdRng::seed_from_u64(1);
        assert_eq!(seagun_damage(100, 0, &mut rng), 0);
    }

    #[test]
    fn gun_range_scales_with_tech() {
        let low = make_ship(100, 0);
        let high = make_ship(100, 200);
        let chr = battleship_chr(); // frnge=10
        assert!(shp_fire_range(&high, &chr) > shp_fire_range(&low, &chr));
    }

    #[test]
    fn gun_range_matches_reference_formula() {
        // effrange(frnge, tech) = techfact(tech, frnge/2); at the type's
        // own base tech there's no frnge boost.
        let chr = battleship_chr();
        let ship = make_ship(100, chr.tech as i16);
        let want = 5.0 * (50.0 + chr.tech as f64) / (200.0 + chr.tech as f64);
        assert!((shp_fire_range(&ship, &chr) - want).abs() < 1e-9);
    }

    #[test]
    fn torpedo_hit_chance_bonus_for_stealthy_firer() {
        let sub_chance = torpedo_hit_chance(2, 2); // visib=2, well under the <6 cutoff
        let battleship_chance = torpedo_hit_chance(2, 35);
        assert!(sub_chance > battleship_chance);
    }

    #[test]
    fn torpedo_hit_chance_decays_with_range() {
        let close = torpedo_hit_chance(0, 35);
        let far = torpedo_hit_chance(20, 35);
        assert!(close > far);
    }

    #[test]
    fn torpedo_damage_roll_bounds() {
        let mut rng = StdRng::seed_from_u64(7);
        for _ in 0..200 {
            let d = torpedo_damage_roll(&mut rng);
            assert!((40..=118).contains(&d), "roll {d} out of bounds");
        }
    }

    #[test]
    fn shp_damage_no_armor_vs_armored() {
        let mut bare = make_ship(100, 100);
        let mut armored = make_ship(100, 100);
        shp_damage(&mut bare, 50, 0);
        shp_damage(&mut armored, 50, 95);
        assert!(armored.effic > bare.effic, "armor should reduce effective damage");
    }

    #[test]
    fn shp_damage_reports_sunk_when_zero() {
        let mut ship = make_ship(0, 100);
        assert!(shp_damage(&mut ship, 0, 0));
    }

    #[test]
    fn shp_is_afloat_checks_effic() {
        let mut ship = make_ship(1, 100);
        assert!(shp_is_afloat(&ship));
        ship.effic = 0;
        assert!(!shp_is_afloat(&ship));
    }

    #[test]
    fn shp_fire_spends_shells_not_mobility() {
        let mut ship = make_ship(100, 100);
        ship.items.set(Item::Gun, 7);
        ship.items.set(Item::Shell, 10);
        ship.items.set(Item::Milit, 20);
        let chr = battleship_chr();
        let mut rng = StdRng::seed_from_u64(3);

        let dam = shp_fire(&mut ship, &chr, &mut rng).expect("should fire");

        assert!(dam > 0);
        assert_eq!(ship.mobil, 60);
        assert!(ship.items.get(Item::Shell) < 10);
    }

    #[test]
    fn shp_fire_none_without_guns() {
        let mut ship = make_ship(100, 100); // no guns/shells/mil loaded
        let chr = battleship_chr();
        let mut rng = StdRng::seed_from_u64(3);
        assert!(shp_fire(&mut ship, &chr, &mut rng).is_none());
    }

    #[test]
    fn torp_at_ship_spends_three_shells_on_miss_too() {
        let mut attacker = make_ship(100, 100);
        attacker.items.set(Item::Gun, 3);
        attacker.items.set(Item::Shell, 10);
        attacker.items.set(Item::Milit, 5);
        let mut defender = make_ship(100, 100);
        let att_chr = submarine_chr();
        let def_chr = battleship_chr();
        // long range -> ~0 hit chance, should reliably miss
        let mut rng = StdRng::seed_from_u64(42);

        let result = shp_torp_at_ship(&mut attacker, &att_chr, &mut defender, &def_chr, 1000, &mut rng);

        assert!(!result.hit);
        assert_eq!(attacker.items.get(Item::Shell), 7, "3 shells spent regardless of hit");
        assert_eq!(defender.effic, 100);
    }

    fn make_ship_uf(uid: i32, fleet: char) -> Ship {
        let mut s = make_ship(100, 100);
        s.uid = uid;
        s.fleet = fleet;
        s
    }

    #[test]
    fn ship_spec_star_matches_any_fleet_or_uid() {
        assert!(ship_spec_matches("*", &make_ship_uf(42, 'c')));
        assert!(ship_spec_matches("*", &make_ship_uf(0, ' ')));
    }

    #[test]
    fn ship_spec_tilde_matches_only_null_fleet() {
        assert!(ship_spec_matches("~", &make_ship_uf(1, ' ')));
        assert!(!ship_spec_matches("~", &make_ship_uf(1, 'c')));
    }

    #[test]
    fn ship_spec_letter_matches_fleet_not_uid() {
        let ship = make_ship_uf(5, 'c');
        assert!(ship_spec_matches("c", &ship));
        assert!(!ship_spec_matches("d", &ship));
        let other = make_ship_uf(99, ' ');
        assert!(!ship_spec_matches("c", &other));
    }

    #[test]
    fn ship_spec_uid_and_range_and_list() {
        assert!(ship_spec_matches("5", &make_ship_uf(5, ' ')));
        assert!(!ship_spec_matches("5", &make_ship_uf(6, ' ')));
        assert!(ship_spec_matches("0-5", &make_ship_uf(3, ' ')));
        assert!(!ship_spec_matches("0-5", &make_ship_uf(6, ' ')));
        assert!(ship_spec_matches("2,14,23", &make_ship_uf(14, ' ')));
        assert!(!ship_spec_matches("2,14,23", &make_ship_uf(15, ' ')));
    }

    #[test]
    fn visib_at_base_tech_equals_raw_stat() {
        let chr = battleship_chr(); // tech: 45
        let ship = make_ship(100, 45);
        assert_eq!(shp_visib(&ship, &chr), chr.visib as f64);
    }

    #[test]
    fn visib_decreases_above_base_tech() {
        let chr = battleship_chr(); // tech: 45
        let low = make_ship(100, 45);
        let high = make_ship(100, 45 + 100); // 100 tech above base -> sqrt(100)/50 = 0.2
        let vis_low = shp_visib(&low, &chr);
        let vis_high = shp_visib(&high, &chr);
        assert!(vis_high < vis_low);
        assert_eq!(vis_high, chr.visib as f64 * 0.8);
    }

    #[test]
    fn visib_never_uses_negative_tech_gap() {
        let chr = battleship_chr(); // tech: 45
        let ship = make_ship(100, 0); // below the type's base tech requirement
        assert_eq!(shp_visib(&ship, &chr), chr.visib as f64);
    }

    #[test]
    fn landing_ship_pays_about_ten_per_sector() {
        let chr = ShipChr::for_type(23).unwrap();
        assert_eq!(chr.sname, "ls");
        let mut ship = make_ship(100, 152);
        ship.ship_type = 23;
        let c = shp_mobcost(&ship, chr);
        assert!((c - 10.17).abs() < 0.05, "ls at tech 152 costs {c}");
        ship.effic = 50;
        assert!(shp_mobcost(&ship, chr) > c * 1.5);
    }
}
