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
// Ported from: src/lib/commands/mfir.c (c_fire)

// "fire" command — gunnery. Ships, artillery land units, and fortress
// sectors can all shoot at a ship or a sector.
//
// Usage: fire <ship|land|fort> <firer-id> <ship|sect> <target-id>
//   fire ship <uid-spec> ship <target-uid>
//   fire ship <uid-spec> sect <x,y>
//   fire land <uid-spec> ship <target-uid>
//   fire land <uid-spec> sect <x,y>
//   fire fort <x,y>       ship <target-uid>
//   fire fort <x,y>       sect <x,y>
//
// <firer-id> for ship/land also accepts a fleet/army letter, "~"
// (unassigned units), a uid range, or a comma list — see 'info fleetadd'
// and 'info army'.
//
// Return fire mirrors c_fire()/defend()/quiet_bigdef()/do_defdam() in
// mfir.c: every shot at a ship or (non-sea) sector draws fire from each of
// the victim's ships, artillery and forts -- and from third parties allied
// to the victim and at war with us -- that can reach the shooter. Each
// defender fires at most once per command; the damage it would deal is
// remembered and charged again to every later shooter it can reach. When
// the command is over, each shooter takes its accumulated return fire
// scaled by (most defenders any one shot drew) / (shots fired), so a lone
// ship picking off one target of a fleet is punished by the whole fleet,
// while a big salvo spreads the defenders' fire across its shooters.

use std::collections::{HashMap, HashSet};

use rand::{Rng, SeedableRng};
use rand::rngs::StdRng;

use empire_db::relations::Relation;
use empire_db::ships::SHIP_MINEFF;
use empire_db::{land_units, nations, news, relations, sectors, ships, telegrams};
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land::LandUnit;
use empire_types::land_chr::LandChr;
use empire_types::news::NewsVerb;
use empire_types::sector::{Sector, SectorType};
use empire_types::ship::Ship;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use super::ctx::CmdCtx;
use super::sector_sel::parse_rel_xy;
use crate::subs::damage;
use crate::subs::fortsub::{fort_can_fire, fortgun_damage, fortrange};
use crate::subs::geo::map_dist;
use crate::subs::lndsub::{land_spec_matches, lnd_can_fire, lnd_fire_range, lnd_fire_shot};
use crate::subs::lookout::prship;
use crate::subs::shpsub::{
    ship_spec_matches, shp_can_fire, shp_damage, shp_dchrg, shp_fire, shp_fire_range, shp_torprange,
    torpedo_damage_roll, torpedo_hit_chance,
};
use crate::subs::supply::{lnd_supply, shp_supply};
use crate::subs::tech::roundrange;

/// Defenders are only looked for this far from the shooter
/// (`snxtitem_dist(..., 8)` in quiet_bigdef()).
const DEFEND_MAX_RANGE: i32 = 8;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.len() < 4 {
        return "a Usage: fire <ship|land|fort> <firer-id> <ship|sect> <target-id>\n".to_string();
    }
    let (firer_kind, firer_id, target_kind, target_id) = (parts[0], parts[1], parts[2], parts[3]);

    if target_kind != "ship" && target_kind != "sect" {
        return format!("a Unknown target type '{target_kind}' (want ship|sect)\n");
    }
    if !matches!(firer_kind, "ship" | "land" | "fort") {
        return format!("a Unknown firer type '{firer_kind}' (want ship|land|fort)\n");
    }

    // Firers draw shells from the supply network before the shoot:
    // ships enough for their guns (and depth charges), artillery one
    // shot's ammo.  ref: shp_supply()/lnd_supply() in landgun.c
    {
        let mut rng = StdRng::from_entropy();
        if firer_kind == "ship" {
            for mut s in ships::get_all(ctx.db).await.unwrap_or_default() {
                if (s.own != ctx.cnum && !ctx.is_deity) || s.own == 0 || !ship_spec_matches(firer_id, &s) {
                    continue;
                }
                let Some(mc) = ShipChr::for_type(s.ship_type as usize) else { continue };
                let guns = (s.items.get(Item::Gun) as i32).min(mc.glim);
                let mut want = (guns + 1) / 2;
                if mc.flags.contains(ShipChrFlags::DCH) {
                    want = want.max(2);
                }
                if want > 0 {
                    shp_supply(ctx, &mut s, Item::Shell, want, &mut rng).await;
                }
            }
        } else if firer_kind == "land" {
            for mut u in land_units::get_all(ctx.db).await.unwrap_or_default() {
                if (u.own != ctx.cnum && !ctx.is_deity) || u.own == 0 || !land_spec_matches(firer_id, &u) {
                    continue;
                }
                let Some(lc) = empire_types::land_chr::LandChr::for_type(u.land_type as usize) else { continue };
                if lc.frg > 0 && lc.ammo > 0 {
                    lnd_supply(ctx, &mut u, Item::Shell, lc.ammo, &mut rng).await;
                }
            }
        }
    }

    let mut w = match World::load(ctx).await {
        Ok(w) => w,
        Err(e) => return format!("a DB error: {e}\n"),
    };

    let target = match w.resolve_target(target_kind, target_id, ctx) {
        Ok(t) => t,
        Err(e) => return e,
    };

    let firers: Vec<Firer> = match firer_kind {
        "ship" => {
            let v: Vec<Firer> = w.ships.iter().enumerate()
                .filter(|(_, s)| (s.own == ctx.cnum || ctx.is_deity) && s.own != 0
                    && ship_spec_matches(firer_id, s))
                .map(|(i, _)| Firer::Ship(i)).collect();
            if v.is_empty() { return "a No ships match that specification.\n".to_string(); }
            v
        }
        "land" => {
            let v: Vec<Firer> = w.units.iter().enumerate()
                .filter(|(_, u)| (u.own == ctx.cnum || ctx.is_deity) && u.own != 0
                    && land_spec_matches(firer_id, u))
                .map(|(i, _)| Firer::Land(i)).collect();
            if v.is_empty() { return "a No land units match that specification.\n".to_string(); }
            v
        }
        _ => {
            let Some((rx, ry)) = parse_rel_xy(firer_id) else {
                return format!("a Bad sector specification '{firer_id}'\n");
            };
            let (fx, fy) = (ctx.x_abs(rx), ctx.y_abs(ry));
            let Some(&i) = w.coord.get(&(fx, fy)) else {
                return format!("a Sector {} doesn't exist\n", ctx.format_xy(fx, fy));
            };
            if w.sectors[i].own != ctx.cnum && !ctx.is_deity {
                return "a That sector isn't yours\n".to_string();
            }
            vec![Firer::Fort(i)]
        }
    };

    let mut rng = StdRng::from_entropy();
    let mut out = String::new();
    let mut battle = Battle::default();

    for firer in firers {
        w.fire_one(ctx, firer, target, &mut battle, &mut rng, &mut out).await;
    }

    w.return_fire(ctx, &battle, &mut out).await;

    if out.is_empty() {
        out.push_str("1 Nothing fired.\n");
    }
    if let Err(e) = w.save(ctx).await {
        out.push_str(&format!("1 Warning: error saving: {e}\n"));
    }
    out.push_str("0 fire\n");
    out
}

// ── Model ─────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Firer { Ship(usize), Land(usize), Fort(usize) }

#[derive(Clone, Copy)]
enum Target { Ship(usize), Sect(usize) }

/// What return fire lands on: the firing ship, or the sector a land unit
/// or fort fired from (4.4.1 aims return fire at an artillery unit's
/// sector, not the unit itself).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum AttKey { Ship(usize), Sect(usize) }

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DefKey { Ship(usize), Land(usize), Sect(usize) }

#[derive(Default)]
struct Battle {
    /// Damage each defender deals per shot, once it has fired (flist `dl`).
    defended: HashMap<DefKey, i32>,
    /// Return fire owed: (shooter, damage, defending nation) (flist `al`).
    fired: Vec<(AttKey, i32, u8)>,
    /// Shots that actually left the barrel.
    nfiring: i32,
    /// Most defenders any single shot drew.
    ndefending: i32,
}

struct World {
    ships: Vec<Ship>,
    units: Vec<LandUnit>,
    sectors: Vec<Sector>,
    coord: HashMap<(Coord, Coord), usize>,
    tech: HashMap<u8, f64>,
    rel: HashMap<(u8, u8), Relation>,
    dirty_ships: HashSet<usize>,
    dirty_units: HashSet<usize>,
    dirty_sects: HashSet<usize>,
}

impl World {
    async fn load(ctx: &CmdCtx<'_>) -> Result<Self, String> {
        let ships = ships::get_all(ctx.db).await.map_err(|e| e.to_string())?;
        let units = land_units::get_all(ctx.db).await.map_err(|e| e.to_string())?;
        let sectors = sectors::get_all(ctx.db).await.map_err(|e| e.to_string())?;
        let tech = nations::get_all(ctx.db).await.map_err(|e| e.to_string())?
            .into_iter().map(|n| (n.cnum, n.tech)).collect();
        let coord = sectors.iter().enumerate().map(|(i, s)| ((s.x, s.y), i)).collect();
        Ok(World {
            ships, units, sectors, coord, tech,
            rel: HashMap::new(),
            dirty_ships: HashSet::new(),
            dirty_units: HashSet::new(),
            dirty_sects: HashSet::new(),
        })
    }

    fn resolve_target(&self, kind: &str, id: &str, ctx: &CmdCtx<'_>) -> Result<Target, String> {
        if kind == "ship" {
            let uid: i32 = id.parse().map_err(|_| format!("a Bad ship uid '{id}'\n"))?;
            return self.ships.iter()
                .position(|s| s.uid == uid && s.own != 0)
                .map(Target::Ship)
                .ok_or_else(|| format!("a No ship #{uid}\n"));
        }
        let Some((rx, ry)) = parse_rel_xy(id) else {
            return Err(format!("a Bad sector specification '{id}'\n"));
        };
        let (tx, ty) = (ctx.x_abs(rx), ctx.y_abs(ry));
        self.coord.get(&(tx, ty)).map(|&i| Target::Sect(i))
            .ok_or_else(|| format!("a Sector {} doesn't exist\n", ctx.format_xy(tx, ty)))
    }

    async fn relation(&mut self, ctx: &CmdCtx<'_>, from: u8, to: u8) -> Relation {
        if let Some(&r) = self.rel.get(&(from, to)) { return r; }
        let r = relations::get(ctx.db, from, to).await.unwrap_or(Relation::Neutral);
        self.rel.insert((from, to), r);
        r
    }

    /// `feels_like_helping()`: own stuff always defends; a third party only
    /// if allied to the victim and at war with the shooter.
    async fn feels_like_helping(&mut self, ctx: &CmdCtx<'_>, cn: u8, friend: u8, foe: u8) -> bool {
        if cn == 0 || cn == foe { return false; }
        if cn == friend { return true; }
        self.relation(ctx, cn, friend).await == Relation::Allied
            && self.relation(ctx, cn, foe).await == Relation::AtWar
    }

    /// `fortrange()`, rounded with `roundrange()`.
    fn fort_range(&self, s: &Sector, rng: &mut impl Rng) -> i32 {
        roundrange(fortrange(s.effic, self.tech.get(&s.own).copied().unwrap_or(0.0)), rng)
    }

    /// One shot from one firer: eligibility, range, damage, the victim's
    /// return fire is computed (before the damage lands, as in c_fire()),
    /// then the damage is applied.
    async fn fire_one(
        &mut self, ctx: &CmdCtx<'_>, firer: Firer, target: Target,
        battle: &mut Battle, rng: &mut StdRng, out: &mut String,
    ) {
        let (tx, ty) = match target {
            Target::Ship(i) => (self.ships[i].x, self.ships[i].y),
            Target::Sect(i) => (self.sectors[i].x, self.sectors[i].y),
        };
        let wx = ctx.world_x;
        let wy = ctx.world_y;
        // Guns can't hit a submarine; only depth charges can.  Firing guns
        // at one reports it out of range so as not to give it away.
        // ref: c_fire() targ_sub
        let sub_target = match target {
            Target::Ship(t) => ShipChr::for_type(self.ships[t].ship_type as usize)
                .is_some_and(|c| c.flags.contains(ShipChrFlags::SUBMARINE)),
            Target::Sect(_) => false,
        };

        // ── Firer: eligibility, range, the shot itself ──
        let (label, dam, att, ax, ay) = match firer {
            Firer::Ship(i) => {
                let uid = self.ships[i].uid;
                if let Target::Ship(t) = target {
                    if t == i { out.push_str("1 A ship can't fire on itself\n"); return; }
                }
                let Some(mchr) = ShipChr::for_type(self.ships[i].ship_type as usize) else {
                    out.push_str(&format!("1 Ship #{uid}: unknown type — skipped\n"));
                    return;
                };
                if !shp_can_fire(&self.ships[i], mchr) {
                    out.push_str(&format!(
                        "1 Ship #{uid}: not eligible to fire (effic, guns, shells, or crew)\n"));
                    return;
                }
                let range = roundrange(shp_fire_range(&self.ships[i], mchr), rng);
                let depth_charge = sub_target && mchr.flags.contains(ShipChrFlags::DCH);
                if (sub_target && !depth_charge)
                    || map_dist(self.ships[i].x, self.ships[i].y, tx, ty, wx, wy) > range
                {
                    out.push_str(&format!("1 Ship #{uid}: target out of range\n"));
                    return;
                }
                let shot = if depth_charge {
                    shp_dchrg(&mut self.ships[i], mchr, rng)
                } else {
                    shp_fire(&mut self.ships[i], mchr, rng)
                };
                let Some(dam) = shot else {
                    out.push_str(&format!("1 Ship #{uid}: out of ammo\n"));
                    return;
                };
                if depth_charge {
                    out.push_str("1 Kawhomp!!!\n");
                }
                let s = &mut self.ships[i];
                s.mobil = (s.mobil as i32 - 15).max(-100) as i8;
                self.dirty_ships.insert(i);
                (format!("Ship #{uid}"), dam, AttKey::Ship(i), s.x, s.y)
            }
            Firer::Land(i) => {
                let uid = self.units[i].uid;
                let Some(lchr) = LandChr::for_type(self.units[i].land_type as usize) else {
                    out.push_str(&format!("1 Land unit #{uid}: unknown type — skipped\n"));
                    return;
                };
                if !lnd_can_fire(&self.units[i], lchr) {
                    out.push_str(&format!(
                        "1 Land unit #{uid}: not eligible to fire (effic, guns, shells, or crew)\n"));
                    return;
                }
                let (ux, uy) = (self.units[i].x, self.units[i].y);
                if let Target::Sect(t) = target {
                    if (self.sectors[t].x, self.sectors[t].y) == (ux, uy) {
                        out.push_str(&format!("1 Land unit #{uid}: can't fire on its own sector\n"));
                        return;
                    }
                }
                if sub_target
                    || map_dist(ux, uy, tx, ty, wx, wy) > roundrange(lnd_fire_range(&self.units[i], lchr), rng)
                {
                    out.push_str(&format!("1 Land unit #{uid}: target out of range\n"));
                    return;
                }
                let mut dam = lnd_fire_shot(&mut self.units[i], lchr, rng);
                self.dirty_units.insert(i);
                if dam <= 0 {
                    out.push_str(&format!("1 Land unit #{uid}: out of ammo\n"));
                    return;
                }
                // Artillery is less accurate against a moving ship.
                if matches!(target, Target::Ship(_)) && rng.gen_bool((lchr.acc as f64 / 100.0).clamp(0.0, 1.0)) {
                    dam = (dam as f64 / 2.0).round() as i32;
                }
                let Some(&si) = self.coord.get(&(ux, uy)) else { return };
                (format!("Land unit #{uid}"), dam, AttKey::Sect(si), ux, uy)
            }
            Firer::Fort(i) => {
                let (fx, fy) = (self.sectors[i].x, self.sectors[i].y);
                if let Target::Sect(t) = target {
                    if t == i { out.push_str("1 A fort can't fire on itself\n"); return; }
                }
                if !fort_can_fire(&self.sectors[i]) {
                    out.push_str("1 That fortress can't fire (effic, guns, shells, or militia)\n");
                    return;
                }
                if sub_target || map_dist(fx, fy, tx, ty, wx, wy) > self.fort_range(&self.sectors[i], rng) {
                    out.push_str("1 Target out of range\n");
                    return;
                }
                let dam = fort_shot(&mut self.sectors[i], rng);
                self.dirty_sects.insert(i);
                (format!("Fortress {}", ctx.format_xy(fx, fy)), dam, AttKey::Sect(i), fx, fy)
            }
        };
        battle.nfiring += 1;

        // ── Who is being shot, and do they shoot back? ──
        let (vict, bogus) = match target {
            Target::Ship(t) => (self.ships[t].own, false),
            Target::Sect(t) => {
                let s = &self.sectors[t];
                (s.own, matches!(s.sector_type, SectorType::Sea | SectorType::Sanctuary))
            }
        };
        if !bogus {
            let att_is_ship = matches!(att, AttKey::Ship(_));
            let (defdam, ndef) = self.quiet_bigdef(ctx, battle, rng, vict, ctx.cnum, ax, ay, att_is_ship).await;
            if defdam > 0 {
                battle.ndefending = battle.ndefending.max(ndef);
                battle.fired.push((att, defdam, vict));
            }
        }

        // ── Damage lands ──
        match target {
            Target::Ship(t) => {
                let Some(def_mchr) = ShipChr::for_type(self.ships[t].ship_type as usize) else { return };
                let name = prship(&self.ships[t], def_mchr);
                shp_damage(&mut self.ships[t], dam, def_mchr.armor);
                self.dirty_ships.insert(t);
                let v = &self.ships[t];
                out.push_str(&format!(
                    "1 {label} fires: {dam} damage to {name} in {} (effic now {}%)\n",
                    ctx.format_xy(v.x, v.y), v.effic.max(0)
                ));
                if v.effic < SHIP_MINEFF {
                    out.push_str(&format!("1 {name} sunk!\n"));
                }
                if vict != ctx.cnum && vict != 0 {
                    let _ = news::add_news(ctx.db, ctx.cnum, NewsVerb::ShpShell as u8, vict, 1).await;
                    let body = format!("Country #{} shelled {name} for {dam} damage.", ctx.cnum);
                    let _ = telegrams::send(ctx.db, vict, 0, telegrams::TEL_NORM, &body).await;
                }
            }
            Target::Sect(t) => {
                let s = &mut self.sectors[t];
                let old = s.effic;
                if !bogus {
                    s.effic = damage::damage(s.effic as i32, dam.clamp(0, 100)) as i8;
                    self.dirty_sects.insert(t);
                }
                let s = &self.sectors[t];
                out.push_str(&format!(
                    "1 {label} fires at {}: {dam} damage (effic {old}% -> {}%)\n",
                    ctx.format_xy(s.x, s.y), s.effic
                ));
                if vict != ctx.cnum && vict != 0 {
                    let _ = news::add_news(ctx.db, ctx.cnum, NewsVerb::SctShell as u8, vict, 1).await;
                    let body = format!("Country #{} shelled sector {} for {dam} damage.",
                        ctx.cnum, xy_for(ctx, vict, s.x, s.y).await);
                    let _ = telegrams::send(ctx.db, vict, 0, telegrams::TEL_NORM, &body).await;
                }
            }
        }
    }

    /// `quiet_bigdef()`: every ship, artillery unit and fort that feels like
    /// helping `own` against `aown` and can reach (ax,ay) fires once (or
    /// reuses its earlier shot). Returns (average damage, number firing).
    #[allow(clippy::too_many_arguments)]
    async fn quiet_bigdef(
        &mut self, ctx: &CmdCtx<'_>, battle: &mut Battle, rng: &mut StdRng,
        own: u8, aown: u8, ax: Coord, ay: Coord, att_is_ship: bool,
    ) -> (i32, i32) {
        if own == 0 { return (0, 0); }
        let (wx, wy) = (ctx.world_x, ctx.world_y);
        let mut dam = 0;
        let mut nfiring = 0;

        for i in 0..self.ships.len() {
            let s = &self.ships[i];
            let dist = map_dist(s.x, s.y, ax, ay, wx, wy);
            if dist > DEFEND_MAX_RANGE { continue; }
            let cn = s.own;
            if !self.feels_like_helping(ctx, cn, own, aown).await { continue; }
            let s = &self.ships[i];
            let Some(mchr) = ShipChr::for_type(s.ship_type as usize) else { continue };
            let key = DefKey::Ship(i);
            let dam2 = if mchr.flags.contains(ShipChrFlags::SUBMARINE) {
                // Subs answer only shots from ships, with torpedoes.
                if !att_is_ship || roundrange(shp_torprange(s, mchr), rng) < dist { continue; }
                let d = match battle.defended.get(&key) {
                    Some(&d) => d,
                    None => {
                        let Some(d) = sub_torp(&mut self.ships[i], mchr, rng) else { continue };
                        self.dirty_ships.insert(i);
                        d
                    }
                };
                if rng.gen::<f64>() < torpedo_hit_chance(dist, mchr.visib) { d } else { 0 }
            } else {
                if roundrange(shp_fire_range(s, mchr), rng) < dist { continue; }
                match battle.defended.get(&key) {
                    Some(&d) => d,
                    None => {
                        if !shp_can_fire(s, mchr) { continue; }
                        let Some(d) = shp_fire(&mut self.ships[i], mchr, rng) else { continue };
                        self.dirty_ships.insert(i);
                        let _ = news::add_news(ctx.db, cn, NewsVerb::FireBack as u8, aown, 1).await;
                        d
                    }
                }
            };
            nfiring += 1;
            battle.defended.entry(key).or_insert(dam2);
            dam += dam2;
        }

        for i in 0..self.units.len() {
            let u = &self.units[i];
            let dist = map_dist(u.x, u.y, ax, ay, wx, wy);
            if dist > DEFEND_MAX_RANGE { continue; }
            let cn = u.own;
            if !self.feels_like_helping(ctx, cn, own, aown).await { continue; }
            let u = &self.units[i];
            let Some(lchr) = LandChr::for_type(u.land_type as usize) else { continue };
            if roundrange(lnd_fire_range(u, lchr), rng) < dist { continue; }
            let key = DefKey::Land(i);
            let mut dam2 = match battle.defended.get(&key) {
                Some(&d) => d,
                None => {
                    if !lnd_can_fire(u, lchr) { continue; }
                    let d = lnd_fire_shot(&mut self.units[i], lchr, rng);
                    self.dirty_units.insert(i);
                    if d <= 0 { continue; }
                    let _ = news::add_news(ctx.db, cn, NewsVerb::FireBack as u8, aown, 1).await;
                    d
                }
            };
            nfiring += 1;
            battle.defended.entry(key).or_insert(dam2);
            if att_is_ship && rng.gen_bool((lchr.acc as f64 / 100.0).clamp(0.0, 1.0)) {
                dam2 = (dam2 as f64 / 2.0).round() as i32;
            }
            dam += dam2;
        }

        for i in 0..self.sectors.len() {
            let s = &self.sectors[i];
            if s.sector_type != SectorType::Fortress { continue; }
            let dist = map_dist(s.x, s.y, ax, ay, wx, wy);
            if dist > DEFEND_MAX_RANGE { continue; }
            let cn = s.own;
            if !self.feels_like_helping(ctx, cn, own, aown).await { continue; }
            let s = &self.sectors[i];
            if self.fort_range(s, rng) < dist { continue; }
            let key = DefKey::Sect(i);
            let dam2 = match battle.defended.get(&key) {
                Some(&d) => d,
                None => {
                    if !fort_can_fire(s) { continue; }
                    let d = fort_shot(&mut self.sectors[i], rng);
                    self.dirty_sects.insert(i);
                    let _ = news::add_news(ctx.db, cn, NewsVerb::FireBack as u8, aown, 1).await;
                    d
                }
            };
            nfiring += 1;
            battle.defended.entry(key).or_insert(dam2);
            dam += dam2;
        }

        if nfiring == 0 { (0, 0) } else { (dam / nfiring, nfiring) }
    }

    /// `do_defdam()`: charge every shooter its return fire, scaled by
    /// defenders/shooters.
    async fn return_fire(&mut self, ctx: &CmdCtx<'_>, battle: &Battle, out: &mut String) {
        if battle.fired.is_empty() { return; }
        let odds = if battle.nfiring > 0 {
            battle.ndefending as f64 / battle.nfiring as f64
        } else { 1.0 };

        let mut first = true;
        for &(att, defdam, vict) in &battle.fired {
            let dam = (odds * defdam as f64) as i32;
            match att {
                AttKey::Ship(i) => {
                    if self.ships[i].own == 0 || self.ships[i].effic < SHIP_MINEFF { continue; }
                    let Some(mchr) = ShipChr::for_type(self.ships[i].ship_type as usize) else { continue };
                    if first { out.push_str("1\n1 Defenders fire back!\n"); first = false; }
                    let name = prship(&self.ships[i], mchr);
                    shp_damage(&mut self.ships[i], dam, mchr.armor);
                    self.dirty_ships.insert(i);
                    let s = &self.ships[i];
                    out.push_str(&format!(
                        "1 Return fire hit {name} in {} for {dam} damage (effic now {}%)\n",
                        ctx.format_xy(s.x, s.y), s.effic.max(0)
                    ));
                    if s.effic < SHIP_MINEFF {
                        out.push_str(&format!("1 {name} sunk!\n"));
                    }
                    if vict != 0 {
                        let body = format!("Return fire hit {name} in {} for {dam} damage.",
                            xy_for(ctx, vict, s.x, s.y).await);
                        let _ = telegrams::send(ctx.db, vict, 0, telegrams::TEL_NORM, &body).await;
                    }
                }
                AttKey::Sect(i) => {
                    if first { out.push_str("1\n1 Defenders fire back!\n"); first = false; }
                    let s = &mut self.sectors[i];
                    s.effic = damage::damage(s.effic as i32, dam.clamp(0, 100)) as i8;
                    self.dirty_sects.insert(i);
                    let (x, y) = (s.x, s.y);
                    out.push_str(&format!(
                        "1 Return fire hit sector {} for {dam} damage\n", ctx.format_xy(x, y)));
                    if vict != 0 {
                        let body = format!("Return fire hit sector {} for {dam} damage.",
                            xy_for(ctx, vict, x, y).await);
                        let _ = telegrams::send(ctx.db, vict, 0, telegrams::TEL_NORM, &body).await;
                    }
                }
            }
        }
    }

    async fn save(&self, ctx: &CmdCtx<'_>) -> Result<(), String> {
        for &i in &self.dirty_ships {
            ships::put(ctx.db, &self.ships[i]).await.map_err(|e| e.to_string())?;
        }
        for &i in &self.dirty_units {
            land_units::put(ctx.db, &self.units[i]).await.map_err(|e| e.to_string())?;
        }
        for &i in &self.dirty_sects {
            sectors::put(ctx.db, &self.sectors[i]).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

// ── Single shots ──────────────────────────────────────────────────────────────

/// `shp_torp(sp, 0)`: a submarine's torpedo (3 shells), damage rolled here,
/// hit chance rolled by the caller.
fn sub_torp(s: &mut Ship, mchr: &ShipChr, rng: &mut impl Rng) -> Option<i32> {
    if !mchr.flags.contains(ShipChrFlags::TORP)
        || s.effic < 60
        || s.items.get(Item::Gun) <= 0
        || s.items.get(Item::Shell) < 3
        || s.items.get(Item::Milit) < 1
    {
        return None;
    }
    s.items.add(Item::Shell, -3);
    Some(torpedo_damage_roll(rng))
}

/// `fort_fire()`: one shell, damage scaled by guns (max 7) and efficiency.
fn fort_shot(s: &mut Sector, rng: &mut impl Rng) -> i32 {
    let dam = fortgun_damage(s.effic, s.items.get(Item::Gun) as i32, rng);
    s.items.add(Item::Shell, -1);
    dam
}

/// Coordinates as `cnum` sees them (relative to their capital), for
/// telegrams sent to another nation.
async fn xy_for(ctx: &CmdCtx<'_>, cnum: u8, x: Coord, y: Coord) -> String {
    match nations::get_by_cnum(ctx.db, cnum).await {
        Ok(Some(n)) => crate::subs::geo::format_xy(&n, x, y, ctx.world_x, ctx.world_y),
        _ => format!("{x},{y}"),
    }
}
