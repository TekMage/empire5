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
// Ported from: src/lib/subs/attsub.c (att_fight, take_casualty,
// get_ototal, get_dtotal, sector_strength) and src/lib/subs/lndsub.c
// (attack_val, defense_val, lnd_take_casualty, lnd_takemob)

// Ground combat shared by attack and assault: one casualty at a time,
// odds from the two sides' strengths.  Pure functions over pre-loaded
// data; the commands load, print and persist.

use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land::{LandUnit, LAND_MIN_EFF};
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::sector::{MobType, Sector, SectorType};

use rand::Rng;

use crate::subs::lndsub::lnd_mobcost;
use crate::subs::revolt::LAND_MIL;

/// econfig assault_penalty: attack factor for non-marine assault troops.
pub const ASSAULT_PENALTY: f64 = 0.5;
/// econfig combat_mob: mobility units spend for combat.
pub const COMBAT_MOB: f64 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Attack,
    Assault,
}

impl Mode {
    pub fn verb(self) -> &'static str {
        match self {
            Mode::Attack => "attacking",
            Mode::Assault => "assaulting",
        }
    }
}

// ── Strength ─────────────────────────────────────────────────────────────────

/// Defensive strength of a sector type at 100% (sect.config dstr).
pub fn sector_dstr(t: SectorType) -> f64 {
    use SectorType::*;
    match t {
        Sea => 0.0,
        Mountain | Fortress => 4.0,
        Sanctuary | Wasteland => 99.0,
        Wilderness | Capital | UraniumMine | Mine | GoldMine | NuclearPlant | Enlist => 2.0,
        Airfield => 1.25,
        Highway | BridgeHead | BridgeSpan => 1.0,
        Bank => 2.25,
        _ => 1.5,
    }
}

/// Offensive strength of a sector type at 100% (sect.config ostr).
pub fn sector_ostr(t: SectorType) -> f64 {
    use SectorType::*;
    match t {
        Sea | Sanctuary | Wasteland => 0.0,
        Fortress => 2.0,
        _ => 1.0,
    }
}

/// Defensive multiplier of a sector held against you.  ref: sector_strength()
pub fn sector_strength(s: &Sector) -> f64 {
    let def = s.defense_value() as f64 / 100.0;
    let base = if s.sector_type == SectorType::Mountain { 2.0 } else { 1.0 };
    let dstr = sector_dstr(s.sector_type);
    let d = base + (dstr - base) * def;
    d.max(base).min(dstr.max(base))
}

/// Multiplier for troops and units fighting out of sector `s`.
/// Your own sectors lend their offensive strength; anyone else's (an
/// ally's) lends its defensive strength.  ref: att_combat_eff()
pub fn attack_eff(s: &Sector, attacker: u8) -> f64 {
    if s.own == attacker {
        let eff = s.effic as f64 / 100.0;
        1.0 + (sector_ostr(s.sector_type) - 1.0) * eff
    } else {
        sector_strength(s)
    }
}

/// Mobility per mil (MOB_MOVE) or per march (MOB_MARCH) for the attacker
/// to enter `target`: priced as if he already owned it, with no mobility
/// there.  ref: att_mobcost()
pub fn att_mobcost(target: &Sector, attacker: u8, mobtype: MobType) -> f64 {
    let mut s = target.clone();
    s.own = attacker;
    s.mobil = 0;
    s.mcost(mobtype)
}

/// Land unit attack/defence value scaled by tech above the type's own.
/// ref: LND_ATTDEF in src/lib/global/land.c
fn lnd_attdef(base: f32, tech_over: i32) -> f64 {
    let t = tech_over.max(0) as f64;
    (base as f64 * (1.0 + t.sqrt() / 100.0 * 4.0)).min(127.0)
}

pub fn lchr(u: &LandUnit) -> Option<&'static LandChr> {
    LandChr::for_type(u.land_type as usize)
}

fn unit_mil_cap(u: &LandUnit) -> i32 {
    LAND_MIL.get(u.land_type as usize).copied().unwrap_or(0)
}

/// ref: attack_val()
pub fn attack_val(mode: Mode, u: &LandUnit) -> f64 {
    let Some(c) = lchr(u) else { return 0.0 };
    if u.effic < LAND_MIN_EFF {
        return 0.0;
    }
    let men = u.items.get(Item::Milit) as f64;
    let value = men * lnd_attdef(c.att, u.tech as i32 - c.tech) * u.effic as f64 / 100.0;
    match mode {
        Mode::Attack => value,
        Mode::Assault if c.flags.contains(LandChrFlags::MARINE) => value,
        Mode::Assault => ASSAULT_PENALTY * value,
    }
}

/// ref: defense_val()
pub fn defense_val(u: &LandUnit, land_mob_max: i32) -> f64 {
    let Some(c) = lchr(u) else { return 0.0 };
    if u.effic < LAND_MIN_EFF {
        return 0.0;
    }
    let men = u.items.get(Item::Milit) as i32;
    let mut value = men as f64 * lnd_attdef(c.def, u.tech as i32 - c.tech) * u.effic as f64 / 100.0;
    let lmm = land_mob_max.max(1) as f64;
    value *= (lmm + u.harden as f64) / lmm;
    if value < 1.0 && men > 0 && !c.flags.contains(LandChrFlags::SPY) {
        return 1.0;
    }
    value
}

pub fn ldround(x: f64) -> i32 {
    (x + 0.5).floor() as i32
}

pub fn prland(u: &LandUnit) -> String {
    let name = lchr(u).map(|c| c.name).unwrap_or("unit");
    format!("{name} #{}", u.uid)
}

// ── Sides ────────────────────────────────────────────────────────────────────

/// Loose military fighting from one place (a sector or a ship).
pub struct Troops {
    pub troops: i32,
    /// Strength multiplier of where they fight from.
    pub eff: f64,
}

/// A land unit in the fight.  `out` once it dies or leaves the field.
pub struct Fighter {
    pub unit: LandUnit,
    /// Strength multiplier of the sector it fights from (attack only).
    pub eff: f64,
    /// Mobility the attack costs it, charged if it quits the field.
    pub mobcost: f64,
    pub out: bool,
    /// Out-of-supply defenders fight at half strength.  ref: llp->supplied
    pub supplied: bool,
}

impl Fighter {
    pub fn new(unit: LandUnit, eff: f64, mobcost: f64) -> Self {
        Fighter { unit, eff, mobcost, out: false, supplied: true }
    }
}

pub struct Side {
    pub sources: Vec<Troops>,
    pub units: Vec<Fighter>,
}

impl Side {
    pub fn troops(&self) -> i32 {
        self.sources.iter().map(|s| s.troops).sum()
    }

    pub fn bodies(&self) -> i32 {
        self.troops()
            + self.units.iter().filter(|f| !f.out)
                .map(|f| f.unit.items.get(Item::Milit) as i32).sum::<i32>()
    }
}

/// ref: get_ototal()
pub fn ototal(mode: Mode, off: &Side) -> i32 {
    let mut t: f64 = off.sources.iter().map(|s| s.troops as f64 * s.eff).sum();
    for f in off.units.iter().filter(|f| !f.out) {
        t += attack_val(mode, &f.unit) * f.eff;
    }
    ldround(t)
}

/// ref: get_dtotal().  The defender's sources and units share the
/// sector's multiplier, held in `sources[0].eff`.
pub fn dtotal(def: &Side, land_mob_max: i32) -> i32 {
    let eff = def.sources.first().map_or(1.0, |s| s.eff);
    let mut t = def.troops() as f64 * eff;
    for f in def.units.iter().filter(|f| !f.out) {
        let mut d = defense_val(&f.unit, land_mob_max);
        if !f.supplied {
            d /= 2.0;
        }
        t += d * eff;
    }
    ldround(t)
}

pub fn calcodds(o: i32, d: i32) -> f64 {
    if o <= 0 { 0.0 } else if d <= 0 { 1.0 } else { o as f64 / (d + o) as f64 }
}

fn jitter(odds: f64, rng: &mut impl Rng) -> f64 {
    let o = odds + (rng.gen_range(1..=11) - 6) as f64 / 100.0;
    if o < 0.0 { 0.1 } else { o.min(1.0) }
}

// ── The fight ────────────────────────────────────────────────────────────────

pub struct FightEnv<'a> {
    pub mode: Mode,
    pub land_mob_max: i32,
    /// Sectors next to the battlefield, for defenders that retreat.
    pub retreat_sects: &'a [Sector],
    /// Formats coordinates for the defender's messages.
    pub def_xy: &'a (dyn Fn(Coord, Coord) -> String + Sync),
    /// Multiplier on the defence (1.0 = none), e.g. from land mines.
    /// ref: dsupport in att_fight()
    pub dsupport: f64,
}

/// Land mines in a sector the attacker never owned stiffen its
/// defence: +2% per mine, counting at most 20, halved when engineers
/// attack.  ref: get_mine_dsupport()
pub fn mine_dsupport(target: &Sector, attacker: u8, engineers: bool) -> f64 {
    if target.old_own == attacker || target.sector_type == SectorType::Sea {
        return 0.0;
    }
    let mut mines = (target.mines as i32).min(20);
    if engineers {
        mines = (mines as f64 / 2.0).round() as i32;
    }
    mines.max(0) as f64 * 0.02
}

/// Defence strength with support.  ref: get_dtotal()
pub fn dtotal_supported(def: &Side, env: &FightEnv) -> i32 {
    ldround(dtotal(def, env.land_mob_max) as f64 * env.dsupport)
}

pub struct FightResult {
    pub success: bool,
    pub a_cas: i32,
    pub d_cas: i32,
    /// "!" for each defender casualty, "@" for each of ours.
    pub tally: String,
    pub att_msgs: Vec<String>,
    pub def_msgs: Vec<String>,
}

/// Take one casualty from a unit.  Returns the mil lost.
/// ref: lnd_take_casualty()
fn unit_casualty(
    f: &mut Fighter,
    defending: bool,
    env: &FightEnv,
    rng: &mut impl Rng,
    msgs: &mut Vec<String>,
) -> i32 {
    let mobcost = f.mobcost;
    let u = &mut f.unit;
    let taken = u.items.get(Item::Milit) as i32;
    let full = unit_mil_cap(u).max(1);
    let eff_eq = ldround(100.0 / full as f64);
    u.effic = (u.effic as i32 - eff_eq).max(0) as i8;
    let left = (u.items.get(Item::Milit) - 1).max(0);
    u.items.set(Item::Milit, left);
    if u.effic < LAND_MIN_EFF {
        u.effic = 0;
        let verb = if defending { "defending" } else { env.mode.verb() };
        msgs.push(format!("{} dies {} {}!", prland(u), verb, (env.def_xy)(u.x, u.y)));
        f.out = true;
        return taken;
    }
    let taken = taken - u.items.get(Item::Milit) as i32;
    if u.effic as i16 >= u.retreat {
        return taken;
    }
    let ret_chance = u.retreat as i32 - u.effic as i32;
    if rng.gen_range(0..100) >= ret_chance {
        return taken;
    }
    msgs.push(format!("{} fails morale check!", prland(u)));
    u.mission = 0;
    u.harden = 0;

    let mut nowhere = u.ship >= 0 || u.carried_by_land >= 0;
    if !nowhere && defending {
        // Fall back to the most populous neighbour of ours.
        let mut best: Option<(&Sector, f64)> = None;
        if let Some(c) = lchr(u) {
            for s in env.retreat_sects {
                if s.own != u.own || s.sector_type == SectorType::Mountain {
                    continue;
                }
                let cost = lnd_mobcost(u, c, s);
                if cost < 0.0 {
                    continue;
                }
                if best.map_or(true, |(b, _)| s.items.get(Item::Civil) > b.items.get(Item::Civil)) {
                    best = Some((s, cost));
                }
            }
        }
        match best {
            Some((s, cost)) => {
                u.x = s.x;
                u.y = s.y;
                u.mobil = (u.mobil as i32 - cost as i32).max(-127) as i8;
                msgs.push(format!(
                    "{} retreats at {}% efficiency to {}!",
                    prland(u), u.effic, (env.def_xy)(s.x, s.y)
                ));
                f.out = true;
            }
            None => nowhere = true,
        }
    } else if !nowhere {
        // An attacker from a sector simply quits the field.
        u.mobil = (u.mobil as i32 - mobcost as i32).max(-127) as i8;
        f.mobcost = 0.0;
        msgs.push(format!("{} leaves the battlefield at {}% efficiency", prland(u), u.effic));
        f.out = true;
    }
    if nowhere {
        u.effic = (u.effic as i32 - 10).max(0) as i8;
        let left = (u.items.get(Item::Milit) - (full / 10) as i16).max(0);
        u.items.set(Item::Milit, left);
        if u.effic < LAND_MIN_EFF {
            u.effic = 0;
            msgs.push(format!("{} has nowhere to retreat, and dies!", prland(u)));
            f.out = true;
        } else {
            msgs.push(format!("{} has nowhere to retreat and takes extra losses!", prland(u)));
        }
    }
    taken
}

/// Drag one casualty off the field: loose troops first, from the place
/// with the most, then the unit with the most military.
/// ref: take_casualty() with CASUALTY_LUMP 1
fn take_casualty(
    side: &mut Side,
    defending: bool,
    env: &FightEnv,
    rng: &mut impl Rng,
    msgs: &mut Vec<String>,
) -> i32 {
    if let Some(src) = side.sources.iter_mut().filter(|s| s.troops > 0).max_by_key(|s| s.troops) {
        src.troops -= 1;
        return 1;
    }
    let biggest = side.units.iter_mut()
        .filter(|f| !f.out)
        .max_by_key(|f| f.unit.items.get(Item::Milit));
    match biggest {
        Some(f) => unit_casualty(f, defending, env, rng, msgs),
        None => 0,
    }
}

/// Fight it out, one casualty at a time.  ref: att_fight()
pub fn fight(off: &mut Side, def: &mut Side, env: &FightEnv, rng: &mut impl Rng) -> FightResult {
    let lmm = env.land_mob_max;
    let mut o = ototal(env.mode, off);
    let mut d = dtotal_supported(def, env);
    let mut success = d == 0;
    let (mut a_cas, mut d_cas) = (0, 0);
    let mut tally = String::new();
    let mut att_msgs = Vec::new();
    let mut def_msgs = Vec::new();

    let mut odds = jitter(calcodds(o, d), rng);
    let mut recalc = 7 + rng.gen_range(1..=43);
    while !success && o > 0 {
        if rng.gen_bool(odds.clamp(0.0, 1.0)) {
            tally.push('!');
            d_cas += take_casualty(def, true, env, rng, &mut def_msgs);
            d = dtotal_supported(def, env);
            if d == 0 {
                success = true;
            }
        } else {
            tally.push('@');
            a_cas += take_casualty(off, false, env, rng, &mut att_msgs);
            o = ototal(env.mode, off);
        }
        if (a_cas + d_cas) % 70 == 69 {
            tally.push('\n');
        }
        recalc -= 1;
        if recalc <= 0 {
            recalc = 7 + rng.gen_range(1..=43);
            odds = jitter(calcodds(o, d), rng);
        }
    }
    FightResult { success, a_cas, d_cas, tally, att_msgs, def_msgs }
}

/// Lower every unit's mobility for its share of the losses.  ref: lnd_takemob()
pub fn takemob(units: &mut [Fighter], loss: f64) {
    let mcost = ldround(COMBAT_MOB * loss);
    for f in units.iter_mut() {
        f.unit.mobil = (f.unit.mobil as i32 - mcost).max(-127) as i8;
    }
}

pub fn round_by(n: i32, by: i32) -> i32 {
    ((n + by / 2) / by) * by
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::commodity::Inventory;
    use empire_types::sector::DistEntry;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    pub fn sect(t: SectorType, effic: i8) -> Sector {
        Sector { seqno: Default::default(),
            uid: 0, own: 2, x: 0, y: 0,
            sector_type: t, effic, mobil: 0,
            off: false, loyal: 0, terr: [0; 4], dterr: 0,
            dist_x: 0, dist_y: 0, avail: 0, flags: 0, elev: 0,
            work: 100, coastal: true, new_type: t,
            min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0,
            old_own: 2, che: 0, che_target: 0,
            road: 0, rail: 0, defense: 0,
            items: Inventory::zero(),
            del: [DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        }
    }

    fn env<'a>(mode: Mode, f: &'a (dyn Fn(Coord, Coord) -> String + Sync)) -> FightEnv<'a> {
        FightEnv { mode, land_mob_max: 127, retreat_sects: &[], def_xy: f, dsupport: 1.0 }
    }

    fn side(troops: &[(i32, f64)]) -> Side {
        Side {
            sources: troops.iter().map(|&(t, e)| Troops { troops: t, eff: e }).collect(),
            units: vec![],
        }
    }

    #[test]
    fn sector_strength_scales_with_effic() {
        assert_eq!(sector_strength(&sect(SectorType::Fortress, 0)), 1.0);
        assert_eq!(sector_strength(&sect(SectorType::Fortress, 100)), 4.0);
        assert_eq!(sector_strength(&sect(SectorType::Harbor, 100)), 1.5);
        assert_eq!(sector_strength(&sect(SectorType::Mountain, 0)), 2.0);
    }

    #[test]
    fn own_fortress_doubles_attackers() {
        assert_eq!(attack_eff(&sect(SectorType::Fortress, 100), 2), 2.0);
        assert_eq!(attack_eff(&sect(SectorType::Agri, 100), 2), 1.0);
    }

    #[test]
    fn undefended_sector_falls_without_a_fight() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(Mode::Assault, &xy);
        let mut rng = StdRng::seed_from_u64(1);
        let mut off = side(&[(10, 1.0)]);
        let mut def = side(&[(0, 2.0)]);
        let r = fight(&mut off, &mut def, &e, &mut rng);
        assert!(r.success);
        assert_eq!(r.a_cas + r.d_cas, 0);
    }

    #[test]
    fn big_force_beats_small_garrison() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(Mode::Assault, &xy);
        let mut wins = 0;
        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut off = side(&[(299, 1.0)]);
            let mut def = side(&[(30, 2.0)]);
            let r = fight(&mut off, &mut def, &e, &mut rng);
            assert_eq!(r.a_cas, 299 - off.troops());
            if r.success { wins += 1; assert_eq!(def.troops(), 0); }
        }
        assert!(wins >= 18, "299 vs 30 (x2) should nearly always win, won {wins}");
    }

    #[test]
    fn fortress_holds_against_small_force() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(Mode::Attack, &xy);
        let mut rng = StdRng::seed_from_u64(7);
        let mut off = side(&[(30, 1.0)]);
        let mut def = side(&[(100, 4.0)]);
        let r = fight(&mut off, &mut def, &e, &mut rng);
        assert!(!r.success);
        assert_eq!(off.troops(), 0);
    }

    #[test]
    fn casualties_come_from_the_biggest_source() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(Mode::Attack, &xy);
        let mut rng = StdRng::seed_from_u64(3);
        let mut msgs = vec![];
        let mut off = side(&[(5, 1.0), (9, 1.0)]);
        take_casualty(&mut off, false, &e, &mut rng, &mut msgs);
        assert_eq!(off.sources[1].troops, 8);
        assert_eq!(off.sources[0].troops, 5);
    }

    #[test]
    fn mines_stiffen_defence_unless_engineers() {
        let mut t = sect(SectorType::Wilderness, 100);
        t.old_own = 2;
        t.mines = 30;
        assert!((mine_dsupport(&t, 6, false) - 0.40).abs() < 1e-9);
        assert!((mine_dsupport(&t, 6, true) - 0.20).abs() < 1e-9);
        // Your own old mines don't count against you.
        assert_eq!(mine_dsupport(&t, 2, false), 0.0);
    }

    #[test]
    fn unsupplied_defenders_fight_at_half_strength() {
        let mut items = Inventory::zero();
        items.set(Item::Milit, 100);
        let u = LandUnit { seqno: Default::default(),
            uid: 1, own: 2, x: 0, y: 0, land_type: 2, effic: 100, mobil: 0,
            off: false, tech: 50, army: ' ', opx: 0, opy: 0, mission: 0,
            mission_radius: 0, ship: -1, harden: 0, retreat: 50,
            retreat_flags: empire_types::ship::RetreatFlags::empty(),
            retreat_path: String::new(), scar: 0, items, pstage: 0, ptime: 0,
            carried_by_land: -1, access: 0,
        };
        let mut def = Side {
            sources: vec![Troops { troops: 0, eff: 1.0 }],
            units: vec![Fighter::new(u, 1.0, 0.0)],
        };
        let full = dtotal(&def, 127);
        assert!(full > 0);
        def.units[0].supplied = false;
        assert_eq!(dtotal(&def, 127), ldround(full as f64 / 2.0));
    }

}
