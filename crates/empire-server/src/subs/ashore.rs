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
// What is aboard a ship or land unit about to be broken up: put it ashore,
// or let it go down with the wreck.  ref: unit_drop_cargo() in unitsub.c

use empire_db::{land_units, planes, telegrams, Db, DbResult};
use empire_types::commodity::{Inventory, Item};
use empire_types::land::LandUnit;
use empire_types::plane::Plane;
use empire_types::sector::Sector;
use empire_types::ship::Ship;

use super::combat::prland;
use super::plnsub::prplane;

fn items() -> impl Iterator<Item = Item> {
    (0..Item::COUNT as i32).filter_map(Item::try_from_i32)
}

fn list_items(inv: &Inventory) -> Vec<String> {
    items().filter(|&i| inv.get(i) > 0).map(|i| format!("{} {}", inv.get(i), i.name())).collect()
}

/// Everything aboard one ship or land unit.  Units and planes riding on a
/// land unit that is itself aboard stay with that unit.
pub struct Aboard {
    items: Inventory,
    lands: Vec<LandUnit>,
    planes: Vec<Plane>,
    own: u8,
}

impl Aboard {
    pub async fn ship(db: &Db, s: &Ship) -> DbResult<Aboard> {
        Ok(Aboard {
            items: s.items.clone(),
            lands: land_units::get_on_ship(db, s.uid).await?.into_iter().filter(|u| u.own != 0).collect(),
            planes: planes::get_on_ship(db, s.uid).await?.into_iter().filter(|p| p.own != 0).collect(),
            own: s.own,
        })
    }

    pub async fn land(db: &Db, u: &LandUnit) -> DbResult<Aboard> {
        let (lands, planes) = riding(db, u.uid).await?;
        Ok(Aboard { items: u.items.clone(), lands, planes, own: u.own })
    }

    /// A plane has nothing aboard.
    pub fn nothing() -> Aboard {
        Aboard { items: Inventory::zero(), lands: Vec::new(), planes: Vec::new(), own: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.list().is_empty()
    }

    /// "20 military, 5 guns, infantry #3, F-4 Phantom #7"; empty if nothing.
    pub fn list(&self) -> String {
        let mut l = list_items(&self.items);
        l.extend(self.lands.iter().map(prland));
        l.extend(self.planes.iter().map(prplane));
        l.join(", ")
    }

    /// The goods `sect` has no room for; empty if all of them fit.
    pub fn too_much_for(&self, sect: &Sector) -> String {
        let mut over = Inventory::zero();
        for i in items() {
            over.set(i, (self.items.get(i) - sect.item_room(i)).max(0));
        }
        list_items(&over).join(", ")
    }

    /// Put everything ashore in `sect`, which is changed but not saved.
    /// Goods that don't fit are lost.  Returns what was saved.
    pub async fn put_ashore(mut self, db: &Db, sect: &mut Sector) -> DbResult<String> {
        let max = sect.item_max();
        for i in items() {
            let n = self.items.get(i);
            if n > 0 {
                let lost = sect.items.add_capped(i, n, max);
                self.items.set(i, n - lost);
            }
        }
        for u in &mut self.lands {
            (u.ship, u.carried_by_land, u.x, u.y) = (-1, -1, sect.x, sect.y);
            land_units::put(db, u).await?;
            let (_, planes) = riding(db, u.uid).await?;
            for mut p in planes {
                (p.x, p.y) = (sect.x, sect.y);
                planes::put(db, &p).await?;
            }
        }
        for p in &mut self.planes {
            (p.ship, p.land, p.x, p.y) = (-1, -1, sect.x, sect.y);
            planes::put(db, p).await?;
        }
        Ok(self.list())
    }

    /// Everything is lost with `wreck`, and what rides on the units aboard
    /// too.  Returns what was lost.  Other owners get a telegram.
    pub async fn lose(self, db: &Db, wreck: &str) -> DbResult<String> {
        let mut names = list_items(&self.items);
        let (mut lands, mut planes) = (self.lands, self.planes);
        let mut i = 0;
        while i < lands.len() {
            let (l, p) = riding(db, lands[i].uid).await?;
            lands.extend(l);
            planes.extend(p);
            i += 1;
        }
        names.extend(lands.iter().map(prland));
        names.extend(planes.iter().map(prplane));
        // The innermost first, so that nothing is saved after its carrier.
        for p in planes {
            planes::delete(db, p.uid).await?;
            tell(db, self.own, p.own, &prplane(&p), wreck).await;
        }
        for mut u in lands.into_iter().rev() {
            tell(db, self.own, u.own, &prland(&u), wreck).await;
            (u.effic, u.ship, u.carried_by_land) = (0, -1, -1);
            land_units::put(db, &u).await?;
        }
        Ok(names.join(", "))
    }
}

/// The units and planes riding on land unit `uid`.
async fn riding(db: &Db, uid: i32) -> DbResult<(Vec<LandUnit>, Vec<Plane>)> {
    Ok((
        land_units::get_all(db).await?.into_iter()
            .filter(|u| u.own != 0 && u.carried_by_land == uid).collect(),
        planes::get_all(db).await?.into_iter()
            .filter(|p| p.own != 0 && p.land == uid).collect(),
    ))
}

async fn tell(db: &Db, wrecker: u8, own: u8, what: &str, wreck: &str) {
    if own != wrecker {
        let _ = telegrams::send(db, own, 0, telegrams::TEL_NORM, &format!("Lost with {wreck}: {what}\n")).await;
    }
}
