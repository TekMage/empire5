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
// Ported from: src/lib/commands/assa.c and the A_ASSAULT paths of
// src/lib/subs/attsub.c and src/lib/subs/lndsub.c

// "assault" command: land troops and land units from a ship onto an
// adjacent coastal sector, fighting for it if it is defended.
//
// Usage: assault SECT SHIP [TROOPS] [UNITS]
//
// TROOPS is how many of the ship's military go ashore (default: as many
// as may).  UNITS picks assault-capable land units aboard the ship to
// join in (a land-unit spec such as "*", an army letter or uids;
// default: none).  4.4.1 prompts for both; this server takes them on
// the command line instead.
//
// Not ported: support fire from forts, ships, artillery and planes
// (no ground-combat support exists in this server yet), defensive
// reacting units, plague and the capital-capture cascade.


use empire_db::{land_units, nations, news, planes, relations, sectors, ships, telegrams};
use empire_db::relations::Relation;
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land::{LandUnit, LAND_MIN_EFF};
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::news::NewsVerb;
use empire_types::sector::{Sector, SectorType};
use empire_types::sector_chr::SectorChr;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;
use crate::subs::attsub::at_war;
use crate::subs::damage::{damage, eff_damage};
use crate::subs::geo::neighbors;
use crate::subs::lndsub::{land_spec_matches, lnd_mobcost};
use crate::subs::revolt::{hap_fact, LAND_MIL};
use crate::subs::takeover::{takeover_land_unit, takeover_plane, takeover_sector};

/// econfig assault_penalty: attack factor for non-marine assault troops.
const ASSAULT_PENALTY: f64 = 0.5;
/// econfig combat_mob: mobility units spend for combat.
const COMBAT_MOB: f64 = 5.0;

// ── Strength tables ──────────────────────────────────────────────────────────

/// Defensive strength multiplier of a sector type at 100% (sect.config dstr).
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

/// Defensive multiplier of an enemy sector.  ref: sector_strength()
pub fn sector_strength(s: &Sector) -> f64 {
    let def = s.defense_value() as f64 / 100.0;
    let base = if s.sector_type == SectorType::Mountain { 2.0 } else { 1.0 };
    let dstr = sector_dstr(s.sector_type);
    let d = base + (dstr - base) * def;
    d.max(base).min(dstr.max(base))
}

/// Land unit attack/defence value scaled by tech above the type's own.
/// ref: LND_ATTDEF in src/lib/global/land.c
fn lnd_attdef(base: f32, tech_over: i32) -> f64 {
    let t = tech_over.max(0) as f64;
    (base as f64 * (1.0 + t.sqrt() / 100.0 * 4.0)).min(127.0)
}

fn lchr(u: &LandUnit) -> Option<&'static LandChr> {
    LandChr::for_type(u.land_type as usize)
}

fn unit_mil_cap(u: &LandUnit) -> i32 {
    LAND_MIL.get(u.land_type as usize).copied().unwrap_or(0)
}

/// ref: attack_val(A_ASSAULT, lp)
fn assault_val(u: &LandUnit) -> f64 {
    let Some(c) = lchr(u) else { return 0.0 };
    if u.effic < LAND_MIN_EFF {
        return 0.0;
    }
    let men = u.items.get(Item::Milit) as f64;
    let value = men * lnd_attdef(c.att, u.tech as i32 - c.tech) * u.effic as f64 / 100.0;
    if c.flags.contains(LandChrFlags::MARINE) { value } else { ASSAULT_PENALTY * value }
}

/// ref: defense_val(lp)
fn defense_val(u: &LandUnit, land_mob_max: i32) -> f64 {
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

fn ldround(x: f64) -> i32 {
    (x + 0.5).floor() as i32
}

fn prland(u: &LandUnit) -> String {
    let name = lchr(u).map(|c| c.name).unwrap_or("unit");
    format!("{name} #{}", u.uid)
}

// ── The fight ────────────────────────────────────────────────────────────────

/// One side's land unit in the fight.  `out` once it dies or retreats.
pub struct Fighter {
    pub unit: LandUnit,
    pub out: bool,
}

/// One side of the fight: loose troops plus land units.
pub struct Side {
    pub troops: i32,
    pub units: Vec<Fighter>,
    /// Strength multiplier on troops and units (1.0 for the assaulter).
    pub eff: f64,
}

impl Side {
    fn bodies(&self) -> i32 {
        self.troops
            + self.units.iter().filter(|f| !f.out)
                .map(|f| f.unit.items.get(Item::Milit) as i32).sum::<i32>()
    }
}

pub struct FightEnv<'a> {
    pub land_mob_max: i32,
    /// Sectors next to the battlefield, for defenders that retreat.
    pub retreat_sects: &'a [Sector],
    /// Formats coordinates for the defender's messages.
    pub def_xy: &'a (dyn Fn(Coord, Coord) -> String + Sync),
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

fn ototal(off: &Side) -> i32 {
    let mut t = off.troops as f64 * off.eff;
    for f in off.units.iter().filter(|f| !f.out) {
        t += assault_val(&f.unit);
    }
    ldround(t)
}

fn dtotal(def: &Side, lmm: i32) -> i32 {
    let mut t = def.troops as f64 * def.eff;
    for f in def.units.iter().filter(|f| !f.out) {
        t += defense_val(&f.unit, lmm) * def.eff;
    }
    ldround(t)
}

fn calcodds(o: i32, d: i32) -> f64 {
    if o <= 0 { 0.0 } else if d <= 0 { 1.0 } else { o as f64 / (d + o) as f64 }
}

fn jitter(odds: f64, rng: &mut impl Rng) -> f64 {
    let o = odds + (rng.gen_range(1..=11) - 6) as f64 / 100.0;
    if o < 0.0 { 0.1 } else { o.min(1.0) }
}

/// Take one casualty from a unit.  Returns the mil lost.
/// ref: lnd_take_casualty().  Assaulting units can't retreat from the
/// beach; defenders fall back to their most populous neighbour.
fn unit_casualty(
    f: &mut Fighter,
    defending: bool,
    env: &FightEnv,
    rng: &mut impl Rng,
    msgs: &mut Vec<String>,
) -> i32 {
    let u = &mut f.unit;
    let taken = u.items.get(Item::Milit) as i32;
    let full = unit_mil_cap(u).max(1);
    let eff_eq = ldround(100.0 / full as f64);
    u.effic = (u.effic as i32 - eff_eq).max(0) as i8;
    u.items.add(Item::Milit, -1);
    if u.items.get(Item::Milit) < 0 {
        u.items.set(Item::Milit, 0);
    }
    if u.effic < LAND_MIN_EFF {
        u.effic = 0;
        let verb = if defending { "defending" } else { "assaulting" };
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

    let mut nowhere = true;
    if defending && u.ship < 0 && u.carried_by_land < 0 {
        let chr = lchr(u);
        let mut best: Option<(&Sector, f64)> = None;
        for s in env.retreat_sects {
            if s.own != u.own || s.sector_type == SectorType::Mountain {
                continue;
            }
            let Some(c) = chr else { continue };
            let cost = lnd_mobcost(u, c, s);
            if cost < 0.0 {
                continue;
            }
            if best.map_or(true, |(b, _)| s.items.get(Item::Civil) > b.items.get(Item::Civil)) {
                best = Some((s, cost));
            }
        }
        if let Some((s, cost)) = best {
            u.x = s.x;
            u.y = s.y;
            u.mobil = (u.mobil as i32 - cost as i32).max(-127) as i8;
            msgs.push(format!(
                "{} retreats at {}% efficiency to {}!",
                prland(u), u.effic, (env.def_xy)(s.x, s.y)
            ));
            f.out = true;
            nowhere = false;
        }
    }
    if nowhere {
        u.effic = (u.effic as i32 - 10).max(0) as i8;
        let lose = (full / 10) as i16;
        let left = (u.items.get(Item::Milit) - lose).max(0);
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

/// Drag one casualty off the field: loose troops first, then the unit
/// with the most military.  ref: take_casualty() with CASUALTY_LUMP 1
fn take_casualty(
    side: &mut Side,
    defending: bool,
    env: &FightEnv,
    rng: &mut impl Rng,
    msgs: &mut Vec<String>,
) -> i32 {
    if side.troops > 0 {
        side.troops -= 1;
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
    let mut o = ototal(off);
    let mut d = dtotal(def, lmm);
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
            d = dtotal(def, lmm);
            if d == 0 {
                success = true;
            }
        } else {
            tally.push('@');
            a_cas += take_casualty(off, false, env, rng, &mut att_msgs);
            o = ototal(off);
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
fn takemob(units: &mut [Fighter], loss: f64) {
    let mcost = ldround(COMBAT_MOB * loss);
    for f in units.iter_mut() {
        f.unit.mobil = (f.unit.mobil as i32 - mcost).max(-127) as i8;
    }
}

/// Mobility an assaulting unit pays to come ashore.  ref: take_move_in_mob()
fn move_in_mob(u: &mut LandUnit, gain: f64, landing_ship: bool) {
    let marine = lchr(u).map_or(false, |c| c.flags.contains(LandChrFlags::MARINE));
    let mob = u.mobil as f64;
    let (mut cost, lim) = if marine { (gain / 2.0, 0.0) } else { (gain, -gain) };
    if !landing_ship {
        cost = cost.max(mob - lim);
    }
    u.mobil = (mob - cost).max(-127.0) as i8;
    u.harden = 0;
}

// ── Command ──────────────────────────────────────────────────────────────────

fn round_by(n: i32, by: i32) -> i32 {
    ((n + by / 2) / by) * by
}

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 2 {
        return "a Usage: assault SECT SHIP [TROOPS] [UNITS]\n".to_string();
    }
    let Some((rx, ry)) = parse_rel_xy(parts[0]) else {
        return format!("a Bad sector: {}\n", parts[0]);
    };
    let tx = ctx.x_abs(rx);
    let ty = ctx.y_abs(ry);
    let Ok(ship_uid) = parts[1].parse::<i32>() else {
        return "a You may only assault from one ship!\n".to_string();
    };
    let troop_req: Option<i32> = match parts.get(2) {
        Some(s) => match s.parse::<i32>() {
            Ok(n) if n >= 0 => Some(n),
            _ => return format!("a Bad number of troops: {s}\n"),
        },
        None => None,
    };
    let unit_spec = parts.get(3).copied().unwrap_or("none");

    let mut out = String::new();
    let here = |x: Coord, y: Coord| ctx.format_xy(x, y);

    // ── Target ──
    let mut target = match sectors::get_at(ctx.db, tx, ty).await {
        Ok(Some(s)) => s,
        Ok(None) => return format!("a Sector {rx},{ry} doesn't exist\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let dchr = SectorChr::for_type(target.sector_type);
    if target.sector_type == SectorType::Mountain || dchr.mob0 < 0.0 {
        return format!("a You can't assault a {} sector!\n", dchr.name);
    }

    // ── Ship ──
    let mut ship = match ships::get(ctx.db, ship_uid).await {
        Ok(Some(s)) if s.own != 0 && (s.own == ctx.cnum || ctx.is_deity) => s,
        Ok(_) => return format!("a Ship #{ship_uid} is not your ship!\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let Some(mcp) = ShipChr::for_type(ship.ship_type as usize) else {
        return "a Unknown ship type\n".to_string();
    };
    let at_target = ship.x == tx && ship.y == ty;
    let adjacent = neighbors(tx, ty, ctx.world_x, ctx.world_y)
        .iter().any(|&(nx, ny)| nx == ship.x && ny == ship.y);
    if !at_target && !adjacent {
        return "a You'll have to get there first...\n".to_string();
    }
    if !at_target {
        match sectors::get_at(ctx.db, ship.x, ship.y).await {
            Ok(Some(s)) if s.sector_type == SectorType::Sea => {}
            _ => return format!(
                "a {} #{} can not assault from that far inland!\n", mcp.name, ship.uid
            ),
        }
    }

    // ── Relations ──
    let def_own = target.own;
    if def_own != 0 && def_own != ctx.cnum && !ctx.is_deity {
        let rel = relations::get(ctx.db, ctx.cnum, def_own).await.unwrap_or(Relation::Neutral);
        if !at_war(ctx.nat.status, rel) {
            let name = match nations::get(ctx.db, def_own as i32).await {
                Ok(Some(n)) => n.name,
                _ => format!("country #{def_own}"),
            };
            return format!("a You are not at war with {name}. Declare war first.\n");
        }
    }
    let def_nat = if def_own != 0 {
        nations::get(ctx.db, def_own as i32).await.ok().flatten()
    } else {
        None
    };
    let def_name = def_nat.as_ref().map(|n| n.name.clone()).unwrap_or_else(|| "unowned".into());

    let def_mil = target.items.get(Item::Milit) as i32;
    out.push_str(&format!(
        "1 {} is a {}% {} {} with approximately {} military.\n",
        here(tx, ty), round_by(target.effic as i32, 10), def_name, dchr.name,
        round_by(def_mil, 10)
    ));

    // ── Troops from the ship (one always stays aboard) ──
    let ship_mil = ship.items.get(Item::Milit) as i32;
    let avail = (ship_mil - 1).max(0);
    let mut max_land = avail;
    if def_own != ctx.cnum && def_mil > 0 {
        if mcp.flags.contains(ShipChrFlags::LAND) {
            max_land = avail;
        } else if mcp.flags.contains(ShipChrFlags::SEMI_LAND) {
            max_land = avail / 4;
            out.push_str(&format!(
                "1 {} #{} can only land a quarter of its troops ({max_land}) against defenders.\n",
                mcp.name, ship.uid
            ));
        } else {
            max_land = avail / 10;
            out.push_str(&format!(
                "1 {} #{} isn't a landing ship and can only land a tenth of its troops ({max_land}) against defenders.\n",
                mcp.name, ship.uid
            ));
        }
    }
    let troops = match troop_req {
        Some(n) if n > max_land => {
            out.push_str(&format!("1 Only {max_land} mil can go ashore from {} #{}.\n", mcp.name, ship.uid));
            max_land
        }
        Some(n) => n,
        None => max_land,
    };

    // ── Land units aboard ──
    let all_units = match land_units::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a DB error: {e}\n"),
    };
    let mut olist: Vec<Fighter> = Vec::new();
    if unit_spec != "none" {
        for u in all_units.iter().filter(|u| {
            u.own == ship.own && u.ship == ship.uid && land_spec_matches(unit_spec, u)
        }) {
            let Some(c) = lchr(u) else { continue };
            if c.flags.contains(LandChrFlags::SUPPLY) || !c.flags.contains(LandChrFlags::ASSAULT) {
                out.push_str(&format!("1 {} can't assault.\n", prland(u)));
                continue;
            }
            if u.effic < LAND_MIN_EFF {
                continue;
            }
            if u.mobil <= 0 {
                out.push_str(&format!("1 {} is out of mobility, and cannot assault\n", prland(u)));
                continue;
            }
            if assault_val(u) < 1.0 && !c.flags.contains(LandChrFlags::SPY) {
                out.push_str(&format!("1 {} has no offensive strength\n", prland(u)));
                continue;
            }
            olist.push(Fighter { unit: u.clone(), out: false });
        }
    }

    let gain = ctx.etu as f64 * ctx.config.rates.land_mob_scale as f64;
    let landing_ship = mcp.flags.contains(ShipChrFlags::LAND);

    // ── Our own sector: just come ashore ──
    if def_own == ctx.cnum {
        if troops == 0 && olist.is_empty() {
            out.push_str("1 No troops for assault...\n0 assault\n");
            return out;
        }
        if troops > 0 {
            out.push_str(&format!("1 You reinforce {} with {troops} troops\n", here(tx, ty)));
        }
        move_ashore(ctx, &mut out, &mut ship, &mut target, troops, &mut olist, gain, landing_ship, here(tx, ty)).await;
        out.push_str("0 assault\n");
        return out;
    }

    let mut rng = StdRng::from_entropy();

    // ── Only spies: sneak ashore ──
    if troops == 0 && !olist.is_empty()
        && olist.iter().all(|f| lchr(&f.unit).map_or(false, |c| c.flags.contains(LandChrFlags::SPY)))
    {
        out.push_str("1 Trying to sneak on shore...\n");
        let rel = if def_own == 0 {
            Relation::Neutral
        } else {
            relations::get(ctx.db, def_own, ctx.cnum).await.unwrap_or(Relation::Neutral)
        };
        for f in olist.iter_mut() {
            let u = &mut f.unit;
            move_in_mob(u, gain, landing_ship);
            u.x = tx;
            u.y = ty;
            u.ship = -1;
            let detect = (110.0 - (u.effic as f64 / 2.0)) / 100.0;
            if rel == Relation::Allied || def_own == 0 || !rng.gen_bool(detect.clamp(0.0, 1.0)) {
                out.push_str(&format!("1 {} made it on shore safely.\n", prland(u)));
            } else if rel <= Relation::Hostile {
                out.push_str(&format!("1 {} was spotted and was killed in the attempt.\n", prland(u)));
                u.effic = 0;
                let body = format!("{} spy shot and killed in {}.\n", ctx.nat.name, here(tx, ty));
                let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
            } else {
                out.push_str(&format!("1 {} was spotted but made it OK.\n", prland(u)));
                let body = format!("{} spy spotted in {}.\n", ctx.nat.name, here(tx, ty));
                let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
            }
            let _ = land_units::put(ctx.db, u).await;
        }
        out.push_str("0 assault\n");
        return out;
    }
    // Spies have no part in a fight.
    olist.retain(|f| {
        lchr(&f.unit).map_or(true, |c| !c.flags.contains(LandChrFlags::SPY))
    });

    let mut off = Side { troops, units: olist, eff: 1.0 };
    let initial = ototal(&off);
    if initial <= 0 {
        if def_own != 0 {
            let body = format!("{} considered assaulting you @{}\n", ctx.nat.name, here(tx, ty));
            let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
        }
        out.push_str("1 No troops for assault...\n0 assault\n");
        return out;
    }
    out.push_str(&format!("1 \n1              Initial attack strength: {initial:>8}\n"));

    // ── Defence ──
    let dlist: Vec<Fighter> = all_units.iter()
        .filter(|u| u.own == def_own && def_own != 0 && u.x == tx && u.y == ty
            && u.ship < 0 && u.carried_by_land < 0)
        .map(|u| Fighter { unit: u.clone(), out: false })
        .collect();
    let mut def = Side {
        troops: def_mil,
        units: dlist,
        eff: sector_strength(&target),
    };
    let mut retreat_sects = Vec::new();
    for (nx, ny) in neighbors(tx, ty, ctx.world_x, ctx.world_y) {
        if let Ok(Some(s)) = sectors::get_at(ctx.db, nx, ny).await {
            retreat_sects.push(s);
        }
    }
    let def_xy = |x: Coord, y: Coord| match def_nat.as_ref() {
        Some(n) => crate::subs::geo::format_xy(n, x, y, ctx.world_x, ctx.world_y),
        None => format!("{x},{y}"),
    };
    let env = FightEnv {
        land_mob_max: ctx.config.rates.land_mob_max,
        retreat_sects: &retreat_sects,
        def_xy: &def_xy,
    };

    let a_troops = off.troops;
    let a_bodies = off.bodies();
    let d_bodies = def.bodies();
    out.push_str(&format!("1               Final assault strength: {:>8}\n", ototal(&off)));
    out.push_str(&format!("1               Final defense strength: {:>8}\n", dtotal(&def, env.land_mob_max)));
    out.push_str(&format!(
        "1                           Final odds: {:>8}%\n",
        (calcodds(ototal(&off), dtotal(&def, env.land_mob_max)) * 100.0) as i32
    ));

    let res = fight(&mut off, &mut def, &env, &mut rng);
    for line in res.tally.lines() {
        out.push_str(&format!("1 {line}\n"));
    }
    for m in &res.att_msgs {
        out.push_str(&format!("1 {m}\n"));
    }
    // The attacker sees what happens to defending units, as in 4.4.1.
    let mut def_tel = String::new();
    for m in &res.def_msgs {
        out.push_str(&format!("1 {m}\n"));
        def_tel.push_str(m);
        def_tel.push('\n');
    }

    // ── Defender aftermath ──
    if res.success {
        target.items.set(Item::Milit, 0);
    } else {
        target.items.set(Item::Milit, def.troops.max(0) as i16);
        if def_mil > 0 && res.d_cas > 0 && target.mobil >= 0 {
            let mob = target.mobil as i32;
            let newmob = damage(mob, 100 * res.d_cas.min(def_mil) / def_mil);
            target.mobil = (mob - (mob - newmob).min(20)) as i8;
        }
    }
    if d_bodies > 0 && res.d_cas > 0 {
        takemob(&mut def.units, res.d_cas as f64 / d_bodies as f64);
    }
    if a_bodies > 0 && res.a_cas > 0 {
        takemob(&mut off.units, res.a_cas as f64 / a_bodies as f64);
    }
    target.effic = eff_damage(target.effic as i32, (res.d_cas + res.a_cas) / 10) as i8;
    for f in &def.units {
        let _ = land_units::put(ctx.db, &f.unit).await;
    }

    // ── Our losses ──
    let lost = a_troops - off.troops;
    ship.items.add(Item::Milit, -(lost as i16));

    out.push_str(&format!("1 - Casualties -\n1      Yours: {}\n1     Theirs: {}\n", res.a_cas, res.d_cas));

    let (verb, action) = if res.success {
        if def_own != 0 { (NewsVerb::AwonSect, "assaulting and taking") }
        else { (NewsVerb::StartCol, "assaulting and taking") }
    } else {
        (NewsVerb::AloseSct, "trying to assault")
    };
    let _ = news::add_news(ctx.db, ctx.cnum, verb as u8, def_own, 1).await;
    if def_own != 0 {
        let body = format!(
            "{} lost {} troops {} {}\nWe lost {} troops defending\n{}",
            ctx.nat.name, res.a_cas, action, def_xy(tx, ty), res.d_cas, def_tel
        );
        let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
    }

    if !res.success {
        out.push_str("1 You have been defeated!\n");
        // Units can't get back aboard under fire.
        for f in off.units.iter_mut() {
            if f.unit.effic >= LAND_MIN_EFF {
                f.unit.effic = 0;
                out.push_str(&format!("1 {} cannot return to the ship, and dies!\n", prland(&f.unit)));
            }
            let _ = land_units::put(ctx.db, &f.unit).await;
        }
        let _ = sectors::put(ctx.db, &target).await;
        let _ = ships::put(ctx.db, &ship).await;
        out.push_str("0 assault\n");
        return out;
    }

    out.push_str(&format!("1 We have secured a beachhead at {}, sir!\n", here(tx, ty)));

    // ── Take the sector (ref: take_def) ──
    let mut survivors: Vec<Fighter> = Vec::new();
    for f in off.units {
        if f.out {
            let _ = land_units::put(ctx.db, &f.unit).await;
        } else {
            survivors.push(f);
        }
    }
    let mut troops_left = off.troops;
    let occupied_by_troop = troops_left > 0;
    if occupied_by_troop {
        troops_left -= 1;
        ship.items.add(Item::Milit, -1);
        target.items.add(Item::Milit, 1);
        out.push_str(&format!("1 1 mil from {} #{} moves into {}\n", mcp.name, ship.uid, here(tx, ty)));
    } else if survivors.is_empty() {
        out.push_str(&format!("1 {} left unoccupied\n", here(tx, ty)));
        if def_own != 0 {
            let body = format!("No enemy troops moved into {} so you still own it!\n", def_xy(tx, ty));
            let _ = telegrams::send(ctx.db, def_own, 0, telegrams::TEL_NORM, &body).await;
        }
        let _ = sectors::put(ctx.db, &target).await;
        let _ = ships::put(ctx.db, &ship).await;
        out.push_str("0 assault\n");
        return out;
    }

    let rng_n = rng.gen_range(0..100);
    let def_hap = def_nat.as_ref().map(|n| n.happiness).unwrap_or(0.0);
    takeover_sector(&mut target, ctx.cnum, hap_fact(ctx.nat.happiness, def_hap), rng_n);

    // Planes and surviving enemy units in the sector change hands.
    if def_own != 0 {
        if let Ok(pls) = planes::get_at_xy(ctx.db, tx, ty).await {
            for mut p in pls {
                if p.ship >= 0 || p.land >= 0 {
                    continue;
                }
                if takeover_plane(&mut p, ctx.cnum, def_own).is_some() {
                    let _ = planes::put(ctx.db, &p).await;
                }
            }
        }
        if let Ok(units) = land_units::get_at_xy(ctx.db, tx, ty).await {
            for mut u in units {
                let is_spy = lchr(&u).map_or(false, |c| c.flags.contains(LandChrFlags::SPY));
                let roll = rng.gen_range(0..100);
                let detect = (110 - u.effic as i32 / 2).max(0);
                if takeover_land_unit(&mut u, ctx.cnum, def_own, roll, is_spy, detect).is_some() {
                    let _ = land_units::put(ctx.db, &u).await;
                }
            }
        }
    }

    // Everyone else comes ashore (ref: att_move_in_off)
    move_ashore(ctx, &mut out, &mut ship, &mut target, troops_left, &mut survivors, gain, landing_ship, here(tx, ty)).await;

    let held = target.items.get(Item::Milit);
    if held > 0 {
        out.push_str(&format!("1 {held} of your troops now occupy {}\n", here(tx, ty)));
    }
    out.push_str("0 assault\n");
    out
}

/// Move troops and units from the ship into the sector.  Troops pack a
/// lunch: each takes its share of the ship's food.  ref: att_move_in_off()
#[allow(clippy::too_many_arguments)]
async fn move_ashore(
    ctx: &CmdCtx<'_>,
    out: &mut String,
    ship: &mut empire_types::ship::Ship,
    target: &mut Sector,
    troops: i32,
    units: &mut [Fighter],
    gain: f64,
    landing_ship: bool,
    where_: String,
) {
    for f in units.iter_mut() {
        move_in_mob(&mut f.unit, gain, landing_ship);
        f.unit.x = target.x;
        f.unit.y = target.y;
        f.unit.ship = -1;
        out.push_str(&format!("1 {} now occupies {where_}\n", prland(&f.unit)));
        let _ = land_units::put(ctx.db, &f.unit).await;
    }
    if troops > 0 {
        let mil_left = ship.items.get(Item::Milit) as i32 - troops;
        let food = ship.items.get(Item::Food) as i32;
        let civ = ship.items.get(Item::Civil) as i32;
        let lunch = ((troops + 1) as f64 * food as f64 / (mil_left + troops + civ) as f64 + 0.5) as i32;
        let lunch = lunch.min(food - 1).max(0);
        ship.items.add(Item::Milit, -(troops as i16));
        ship.items.add(Item::Food, -(lunch as i16));
        target.items.add(Item::Milit, troops as i16);
        let room = 9999 - target.items.get(Item::Food) as i32;
        target.items.add(Item::Food, lunch.min(room) as i16);
    }
    let _ = ships::put(ctx.db, ship).await;
    let _ = sectors::put(ctx.db, target).await;
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::commodity::Inventory;
    use empire_types::sector::DistEntry;

    fn sect(t: SectorType, effic: i8) -> Sector {
        Sector {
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

    fn env<'a>(f: &'a (dyn Fn(Coord, Coord) -> String + Sync)) -> FightEnv<'a> {
        FightEnv { land_mob_max: 127, retreat_sects: &[], def_xy: f }
    }

    #[test]
    fn sector_strength_scales_with_effic() {
        assert_eq!(sector_strength(&sect(SectorType::Fortress, 0)), 1.0);
        assert_eq!(sector_strength(&sect(SectorType::Fortress, 100)), 4.0);
        assert_eq!(sector_strength(&sect(SectorType::Harbor, 100)), 1.5);
        assert_eq!(sector_strength(&sect(SectorType::Mountain, 0)), 2.0);
    }

    #[test]
    fn undefended_sector_falls_without_a_fight() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(&xy);
        let mut rng = StdRng::seed_from_u64(1);
        let mut off = Side { troops: 10, units: vec![], eff: 1.0 };
        let mut def = Side { troops: 0, units: vec![], eff: 2.0 };
        let r = fight(&mut off, &mut def, &e, &mut rng);
        assert!(r.success);
        assert_eq!(r.a_cas + r.d_cas, 0);
    }

    #[test]
    fn big_landing_beats_small_garrison() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(&xy);
        let mut wins = 0;
        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut off = Side { troops: 299, units: vec![], eff: 1.0 };
            let mut def = Side { troops: 30, units: vec![], eff: 2.0 };
            let r = fight(&mut off, &mut def, &e, &mut rng);
            assert_eq!(r.a_cas, 299 - off.troops);
            if r.success { wins += 1; assert_eq!(def.troops, 0); }
        }
        assert!(wins >= 18, "299 vs 30 (x2) should nearly always win, won {wins}");
    }

    #[test]
    fn fortress_holds_against_small_landing() {
        let xy = |x: Coord, y: Coord| format!("{x},{y}");
        let e = env(&xy);
        let mut rng = StdRng::seed_from_u64(7);
        let mut off = Side { troops: 30, units: vec![], eff: 1.0 };
        let mut def = Side { troops: 100, units: vec![], eff: 4.0 };
        let r = fight(&mut off, &mut def, &e, &mut rng);
        assert!(!r.success);
        assert_eq!(off.troops, 0);
    }
}
