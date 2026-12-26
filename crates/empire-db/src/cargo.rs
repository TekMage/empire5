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
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.

// Planes and land units aboard a ship or land unit that is lost are lost
// with it.  In 4.4.1 this happens on every save too: unit_update_cargo().

use std::collections::BTreeMap;

use empire_types::land_chr::LandChr;
use empire_types::plane_chr::PlaneChr;

use crate::{land_units, planes, telegrams, Db, DbResult};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Carrier {
    Ship(i32),
    Land(i32),
}

/// `wreck` has just been saved as lost.  What it carried goes too, down to
/// the planes on the land units aboard, and the owners get a telegram.
pub(crate) async fn go_down_with(db: &Db, wreck: Carrier) -> DbResult<()> {
    let lands = land_units::get_all(db).await?;
    let all_planes = planes::get_all(db).await?;
    let mut lost: BTreeMap<u8, Vec<String>> = BTreeMap::new();
    let mut wrecks = vec![wreck];
    while let Some(w) = wrecks.pop() {
        for u in lands.iter().filter(|u| u.own != 0) {
            if w != Carrier::Ship(u.ship) && w != Carrier::Land(u.carried_by_land) {
                continue;
            }
            sqlx::query("UPDATE land_units SET own=0, effic=0, ship=-1, carried_by_land=-1, \
                         seqno=seqno+1 WHERE uid=?")
                .bind(u.uid).execute(db.pool()).await?;
            let name = LandChr::for_type(u.land_type as usize).map_or("unit", |c| c.name);
            lost.entry(u.own).or_default().push(format!("{name} #{}", u.uid));
            wrecks.push(Carrier::Land(u.uid));
        }
        for p in all_planes.iter().filter(|p| p.own != 0) {
            if w != Carrier::Ship(p.ship) && w != Carrier::Land(p.land) {
                continue;
            }
            planes::delete(db, p.uid).await?;
            let name = PlaneChr::for_type(p.plane_type as usize).map_or("plane", |c| c.name);
            lost.entry(p.own).or_default().push(format!("{name} #{}", p.uid));
        }
    }
    let what = match wreck {
        Carrier::Ship(uid) => format!("ship #{uid}"),
        Carrier::Land(uid) => format!("land unit #{uid}"),
    };
    for (own, names) in lost {
        let body = format!("Lost with {what}: {}\n", names.join(", "));
        // The loss stands even if the news doesn't get through.
        if let Err(e) = telegrams::send(db, own, 0, telegrams::TEL_NORM, &body).await {
            tracing::warn!(own, error = %e, "Can't report lost cargo");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nations::{self, tests::make_nation};
    use crate::{ships::{self, SHIP_MINEFF}, test_db};
    use empire_types::commodity::Inventory;
    use empire_types::land::{LandUnit, LAND_MIN_EFF};
    use empire_types::nation::NatStatus;
    use empire_types::plane::{Plane, PlaneFlags};
    use empire_types::ship::{RetreatFlags, Ship};

    async fn unit(db: &Db, uid: i32, ship: i32, land: i32) {
        let u = LandUnit { seqno: Default::default(),
            uid, own: 1, x: 0, y: 0, land_type: 0, effic: 100, mobil: 60,
            off: false, tech: 50, army: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            ship, harden: 0, retreat: 50,
            retreat_flags: RetreatFlags::empty(), retreat_path: String::new(),
            scar: 0, items: Inventory::zero(),
            pstage: 0, ptime: 0, carried_by_land: land, access: 0,
        };
        land_units::put(db, &u).await.unwrap();
    }

    async fn plane(db: &Db, uid: i32, ship: i32, land: i32) {
        let p = Plane { seqno: Default::default(),
            uid, own: 2, x: 0, y: 0, plane_type: 0, effic: 100, mobil: 60,
            off: false, tech: 100, wing: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            range: 8, harden: 0, ship, land,
            flags: PlaneFlags::empty(), access: 0, theta: 0.0,
        };
        planes::put(db, &p).await.unwrap();
    }

    /// Ship 1 carries unit 1 and plane 1; unit 1 carries plane 2.  Unit 2
    /// carries unit 3; unit 4 and plane 4 are on ship 7.
    async fn world() -> Db {
        let db = test_db().await;
        for cnum in 0..3 {
            let nat = make_nation(cnum as i32, cnum, NatStatus::Active, &format!("Nation {cnum}"));
            nations::put(&db, &nat).await.unwrap();
        }
        let s = Ship { seqno: Default::default(),
            uid: 1, own: 1, x: 0, y: 0, ship_type: 0, effic: 100, mobil: 60,
            off: false, tech: 100, fleet: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            items: Inventory::zero(), pstage: 0, ptime: 0, access: 0, name: String::new(),
            orig_x: 0, orig_y: 0, orig_own: 1,
            retreat_flags: RetreatFlags::empty(), retreat_path: String::new(),
        };
        ships::put(&db, &s).await.unwrap();
        for (uid, ship, land) in [(1, 1, -1), (2, -1, -1), (3, -1, 2), (4, 7, -1)] {
            unit(&db, uid, ship, land).await;
        }
        for (uid, ship, land) in [(1, 1, -1), (2, -1, 1), (4, 7, -1)] {
            plane(&db, uid, ship, land).await;
        }
        db
    }

    async fn left(db: &Db) -> (Vec<i32>, Vec<i32>) {
        (land_units::get_all(db).await.unwrap().iter().filter(|u| u.own != 0).map(|u| u.uid).collect(),
         planes::get_all(db).await.unwrap().iter().map(|p| p.uid).collect())
    }

    #[tokio::test]
    async fn a_ship_takes_its_cargo_down() {
        let db = world().await;
        let mut s = ships::get(&db, 1).await.unwrap().unwrap();
        s.effic = SHIP_MINEFF;
        ships::put(&db, &s).await.unwrap();
        assert_eq!(left(&db).await, (vec![1, 2, 3, 4], vec![1, 2, 4]));
        s.effic = SHIP_MINEFF - 1;
        ships::put(&db, &s).await.unwrap();
        assert_eq!(left(&db).await, (vec![2, 3, 4], vec![4]));
        let mail = telegrams::get_unread(&db, 2).await.unwrap();
        assert_eq!(mail.len(), 1);
        assert!(mail[0].body.starts_with("Lost with ship #1: "), "{}", mail[0].body);
    }

    #[tokio::test]
    async fn a_wrecked_land_unit_is_gone_with_its_cargo() {
        let db = world().await;
        let mut u = land_units::get(&db, 2).await.unwrap().unwrap();
        u.effic = LAND_MIN_EFF - 1;
        land_units::put(&db, &u).await.unwrap();
        assert_eq!(left(&db).await, (vec![1, 4], vec![1, 2, 4]));
    }
}
