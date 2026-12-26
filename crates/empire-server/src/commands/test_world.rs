// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 2024-2026, Dave Nye
//
// Empire is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.

// A small world for testing commands the way a player gives them: a real
// database, a map, and `cmd()` to run a line through the dispatcher.

use empire_config::Config;
use empire_db::{land_units, nations, planes, relations, sectors, ships, telegrams, Db};
use empire_types::commodity::{Inventory, Item};
use empire_types::coords::Coord;
use empire_types::land::LandUnit;
use empire_types::land_chr::LandChr;
use empire_types::nation::{NatStatus, Nation};
use empire_types::plane::{Plane, PlaneFlags};
use empire_types::plane_chr::PlaneChr;
use empire_types::sector::{DistEntry, Sector, SectorType};
use empire_types::ship::{RetreatFlags, Ship};
use empire_types::ship_chr::ShipChr;

use crate::state::GameState;

pub(crate) const RED: u8 = 1;
pub(crate) const BLUE: u8 = 2;

pub(crate) struct TestWorld {
    pub state: GameState,
    pub config: Config,
    dir: std::path::PathBuf,
}

impl Drop for TestWorld {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl TestWorld {
    /// Red (1), Blue (2) and a deity (0) on a 32x16 world: land for x < 16,
    /// sea beyond.  Nobody owns anything; every origin is at 0,0.
    pub async fn new(name: &str) -> TestWorld {
        let dir = std::env::temp_dir().join(format!("empire-cmd-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("empire.db")).await.unwrap();
        for (cnum, name, status) in [(0, "POGO", NatStatus::Deity), (RED, "Red", NatStatus::Active),
                                     (BLUE, "Blue", NatStatus::Active)] {
            let nat = Nation {
                status, money: 100_000, tech: 100.0,
                ..crate::subs::nat_util::tests::make_nation(cnum, name)
            };
            nations::put(&db, &nat).await.unwrap();
        }
        let mut config = Config::default();
        config.game.world_x = 32;
        config.game.world_y = 16;
        config.server.data_dir = dir.clone();
        let mut map = Vec::new();
        for y in 0..16i16 {
            for x in 0..32i16 {
                if (x + y) % 2 == 0 {
                    let t = if x < 16 { SectorType::Wilderness } else { SectorType::Sea };
                    map.push(blank_sector(map.len() as i32, x, y, t));
                }
            }
        }
        sectors::put_many(&db, &map).await.unwrap();
        TestWorld { state: GameState::new(db), config, dir }
    }

    pub fn db(&self) -> &Db {
        &self.state.db
    }

    /// Run `line` as country `cnum`; the reply as the client gets it.
    pub async fn cmd(&self, cnum: u8, line: &str) -> String {
        super::dispatch(line, cnum, &self.state, &self.config, None).await
    }

    /// Change the sector at x,y.
    pub async fn sect(&self, x: Coord, y: Coord, f: impl FnOnce(&mut Sector)) {
        let mut s = self.at(x, y).await;
        f(&mut s);
        sectors::put(self.db(), &s).await.unwrap();
    }

    /// Give `cnum` a 100% sector of type `t` at x,y.
    pub async fn own(&self, cnum: u8, x: Coord, y: Coord, t: SectorType) {
        self.sect(x, y, |s| {
            (s.own, s.old_own, s.sector_type, s.new_type) = (cnum, cnum, t, t);
            (s.effic, s.mobil, s.avail) = (100, 100, 1000);
        }).await;
    }

    pub async fn at(&self, x: Coord, y: Coord) -> Sector {
        sectors::get_at(self.db(), x, y).await.unwrap().unwrap()
    }

    pub async fn nation(&self, cnum: u8, f: impl FnOnce(&mut Nation)) {
        let mut n = self.nat(cnum).await;
        f(&mut n);
        nations::put(self.db(), &n).await.unwrap();
    }

    pub async fn nat(&self, cnum: u8) -> Nation {
        nations::get_by_cnum(self.db(), cnum).await.unwrap().unwrap()
    }

    /// Both sides take the same stand towards each other.
    pub async fn relate(&self, a: u8, b: u8, r: relations::Relation) {
        relations::set(self.db(), a, b, r).await.unwrap();
        relations::set(self.db(), b, a, r).await.unwrap();
    }

    /// Put a 100% land unit of type `sname`.
    pub async fn land(&self, uid: i32, own: u8, x: Coord, y: Coord, sname: &str, f: impl FnOnce(&mut LandUnit)) {
        let t = LandChr::all().iter().position(|c| c.sname == sname).expect("land type");
        let mut u = LandUnit { seqno: Default::default(),
            uid, own, x, y, land_type: t as i8, effic: 100, mobil: 100, off: false,
            tech: 100, army: ' ', opx: x, opy: y, mission: 0, mission_radius: 0,
            ship: -1, harden: 0, retreat: 50, retreat_flags: RetreatFlags::empty(),
            retreat_path: String::new(), scar: 0, items: Inventory::zero(),
            pstage: 0, ptime: 0, carried_by_land: -1, access: 0,
        };
        f(&mut u);
        land_units::put(self.db(), &u).await.unwrap();
    }

    pub async fn unit(&self, uid: i32) -> LandUnit {
        land_units::get(self.db(), uid).await.unwrap().unwrap()
    }

    /// Put a 100% ship of type `sname` with ten crew.
    pub async fn ship(&self, uid: i32, own: u8, x: Coord, y: Coord, sname: &str, f: impl FnOnce(&mut Ship)) {
        let t = ShipChr::all().iter().position(|c| c.sname == sname).expect("ship type");
        let mut s = Ship { seqno: Default::default(),
            uid, own, x, y, ship_type: t as i8, effic: 100, mobil: 100, off: false,
            tech: 100, fleet: ' ', opx: x, opy: y, mission: 0, mission_radius: 0,
            items: Inventory::zero(), pstage: 0, ptime: 0, access: 0, name: String::new(),
            orig_x: x, orig_y: y, orig_own: own, retreat_flags: RetreatFlags::empty(),
            retreat_path: String::new(),
        };
        s.items.set(Item::Milit, 10);
        f(&mut s);
        ships::put(self.db(), &s).await.unwrap();
    }

    pub async fn vessel(&self, uid: i32) -> Ship {
        ships::get(self.db(), uid).await.unwrap().unwrap()
    }

    /// Put a 100% plane of type `sname`.
    pub async fn plane(&self, uid: i32, own: u8, x: Coord, y: Coord, sname: &str, f: impl FnOnce(&mut Plane)) {
        let t = PlaneChr::all().iter().position(|c| c.sname == sname).expect("plane type");
        let mut p = Plane { seqno: Default::default(),
            uid, own, x, y, plane_type: t as i8, effic: 100, mobil: 100, off: false,
            tech: 200, wing: ' ', opx: x, opy: y, mission: 0, mission_radius: 0,
            range: 10, harden: 0, ship: -1, land: -1, flags: PlaneFlags::empty(),
            access: 0, theta: 0.0,
        };
        f(&mut p);
        planes::put(self.db(), &p).await.unwrap();
    }

    pub async fn aircraft(&self, uid: i32) -> Plane {
        planes::get(self.db(), uid).await.unwrap().unwrap()
    }

    /// All telegrams `cnum` has, in one string.
    pub async fn mail(&self, cnum: u8) -> String {
        telegrams::get_unread(self.db(), cnum).await.unwrap()
            .into_iter().map(|t| t.body + "\n").collect()
    }
}

fn blank_sector(uid: i32, x: Coord, y: Coord, t: SectorType) -> Sector {
    Sector { seqno: Default::default(),
        uid, own: 0, x, y, sector_type: t, effic: 0, mobil: 0,
        off: false, loyal: 0, terr: [0; 4], dterr: 0, dist_x: x, dist_y: y,
        avail: 0, flags: 0, elev: 0, work: 100, coastal: false, new_type: t,
        min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0, old_own: 0,
        che: 0, che_target: 0, road: 0, rail: 0, defense: 0,
        items: Inventory::zero(), del: [DistEntry::default(); 26],
        mines: 0, pstage: 0, ptime: 0, fallout: 0,
    }
}
