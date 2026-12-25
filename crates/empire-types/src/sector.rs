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
//
// Ported from: include/sect.h
// Known contributors to the original:
//    Dave Pare
//    Ken Stevens, 1995
//    Steve McClure, 1998

// ref: include/sect.h

use serde::{Deserialize, Serialize};
use crate::coords::{Coord, NatId};
use crate::commodity::Inventory;

/// Sector designation types.  UIDs and mnemonics match Empire 4.4.1 sect.config exactly.
/// The repr(u8) values are the sect.config uid column and are stored in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum SectorType {
    Sea          =  0,  // .  — deep water
    Mountain     =  1,  // ^  — mountain (impassable, produces gold dust)
    Sanctuary    =  2,  // s  — sanctuary (deity-only; new player start zone)
    Wasteland    =  3,  // \  — nuclear wasteland (deity-only)
    Wilderness   =  4,  // -  — unexplored land
    Capital      =  5,  // c  — capital / city
    UraniumMine  =  6,  // u  — uranium mine
    Park         =  7,  // p  — park (happiness)
    DefensePlant =  8,  // d  — defense plant (guns)
    ShellIndus   =  9,  // i  — shell industry
    Mine         = 10,  // m  — mine (iron ore)
    GoldMine     = 11,  // g  — gold mine
    Harbor       = 12,  // h  — harbor (WPKG packing)
    Warehouse    = 13,  // w  — warehouse (WPKG packing)
    Airfield     = 14,  // *  — airfield
    Agri         = 15,  // a  — agribusiness (food)
    OilField     = 16,  // o  — oil field
    LightManuf   = 17,  // j  — light manufacturing (LCM)
    HeavyManuf   = 18,  // k  — heavy manufacturing (HCM)
    Fortress     = 19,  // f  — fortress
    TechCenter   = 20,  // t  — technical center
    ResearchLab  = 21,  // r  — research lab
    NuclearPlant = 22,  // n  — nuclear plant
    Library      = 23,  // l  — library / school (education)
    Highway      = 24,  // +  — highway
    Radar        = 25,  // )  — radar installation
    Headquarters = 26,  // !  — headquarters
    BridgeHead   = 27,  // #  — bridge head
    BridgeSpan   = 28,  // =  — bridge span
    Bank         = 29,  // b  — bank
    Refinery     = 30,  // %  — refinery (petrol)
    Enlist       = 31,  // e  — enlistment center
    Plains       = 32,  // ~  — plains
    BridgeTower  = 33,  // @  — bridge tower
}

impl SectorType {
    pub fn mnemonic(self) -> char {
        match self {
            SectorType::Sea          => '.',
            SectorType::Mountain     => '^',
            SectorType::Sanctuary    => 's',
            SectorType::Wasteland    => '\\',
            SectorType::Wilderness   => '-',
            SectorType::Capital      => 'c',
            SectorType::UraniumMine  => 'u',
            SectorType::Park         => 'p',
            SectorType::DefensePlant => 'd',
            SectorType::ShellIndus   => 'i',
            SectorType::Mine         => 'm',
            SectorType::GoldMine     => 'g',
            SectorType::Harbor       => 'h',
            SectorType::Warehouse    => 'w',
            SectorType::Airfield     => '*',
            SectorType::Agri         => 'a',
            SectorType::OilField     => 'o',
            SectorType::LightManuf   => 'j',
            SectorType::HeavyManuf   => 'k',
            SectorType::Fortress     => 'f',
            SectorType::TechCenter   => 't',
            SectorType::ResearchLab  => 'r',
            SectorType::NuclearPlant => 'n',
            SectorType::Library      => 'l',
            SectorType::Highway      => '+',
            SectorType::Radar        => ')',
            SectorType::Headquarters => '!',
            SectorType::BridgeHead   => '#',
            SectorType::BridgeSpan   => '=',
            SectorType::Bank         => 'b',
            SectorType::Refinery     => '%',
            SectorType::Enlist       => 'e',
            SectorType::Plains       => '~',
            SectorType::BridgeTower  => '@',
        }
    }
}

/// Full sector record.  ref: struct sctstr in sect.h
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sector {
    /// Database version this copy was read at; see `seqno`.  Bumped by
    /// every save, so a save from an out-of-date copy is caught.
    #[serde(default)]
    pub seqno: crate::seqno::Seqno,
    /// Linear index: XYOFFSET(x, y)
    pub uid: i32,
    /// Owner country number (0 = unowned)
    pub own: NatId,
    pub x: Coord,
    pub y: Coord,
    pub sector_type: SectorType,
    /// Efficiency 0–100%
    pub effic: i8,
    /// Mobility units available
    pub mobil: i8,
    /// Production stopped flag
    pub off: bool,

    pub loyal: u8,           // updates until civilians "converted"
    pub terr: [u8; 4],       // territory labels 0-3
    pub dterr: u8,           // deity territory

    /// Road quality 0-100% (`improve road`).  C: sct_road.
    /// Reduces overland movement cost: cost = base - base * 0.009 * road,
    /// i.e. a 100% road takes movement cost down to a tenth of base.
    pub road: u8,
    /// Rail quality 0-100% (`improve rail`).  C: sct_rail.
    /// Rail movement (trains) is only possible where this is non-zero, and
    /// costs base - base * 0.0099 * rail.
    pub rail: u8,
    /// Defense factor 0-100% (`improve defense`).  C: sct_defense.
    /// When the "defense factor" infrastructure is enabled this replaces raw
    /// efficiency as the defensive value of the sector (see sect.h SCT_DEFENSE).
    pub defense: u8,
    pub dist_x: Coord,
    pub dist_y: Coord,
    pub avail: i16,          // available workforce
    pub flags: i16,
    pub elev: i16,
    pub work: u8,            // pct of civs actually working
    pub coastal: bool,
    pub new_type: SectorType,
    pub min: u8,             // ease of mining ore
    pub gmin: u8,            // gold ore amount
    pub fertil: u8,          // soil fertility
    pub oil: u8,             // oil content
    pub uran: u8,            // uranium ore content
    pub old_own: NatId,      // previous owner (for liberation)
    pub che: u8,             // number of guerrillas (0..CHE_MAX=255)
    pub che_target: NatId,   // nation that CHE fights (0 = none)

    pub items: Inventory,

    pub del: [DistEntry; 26], // distribute entries (one per item + direction)
    pub mines: i16,
    pub pstage: i16,         // plague stage
    pub ptime: i16,          // plague time remaining
    pub fallout: i32,
}

/// Most of one commodity a warehouse holds, set at startup from
/// [game] warehouse_item_max.  4.4.1 caps every sector at ITEM_MAX
/// (9999); by default a warehouse holds up to 32767, so it is worth
/// guarding and worth taking.
static WAREHOUSE_ITEM_MAX: std::sync::atomic::AtomicI16 =
    std::sync::atomic::AtomicI16::new(i16::MAX);

/// Set the warehouse capacity (clamped to at least ITEM_MAX).
pub fn set_warehouse_item_max(max: i16) {
    WAREHOUSE_ITEM_MAX.store(
        max.max(crate::commodity::ITEM_MAX),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Current warehouse capacity.
pub fn warehouse_item_max() -> i16 {
    WAREHOUSE_ITEM_MAX.load(std::sync::atomic::Ordering::Relaxed)
}

impl Sector {
    /// Most of any one commodity this sector can hold.
    pub fn item_max(&self) -> i16 {
        if self.sector_type == SectorType::Warehouse {
            warehouse_item_max()
        } else {
            crate::commodity::ITEM_MAX
        }
    }

    /// Room left for `item`.
    pub fn item_room(&self, item: crate::commodity::Item) -> i16 {
        (self.item_max() - self.items.get(item)).max(0)
    }
}

pub const CHE_MAX: u8 = 255;

/// How a mover is traversing land, which decides how terrain, roads and rails
/// combine.  ref: MOB_* in include/path.h
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobType {
    /// Sector mobility spending (`MOB_MOVE`): `move`, `explore`, `tran`.
    Move,
    /// A land unit marching under its own power (`MOB_MARCH`).
    March,
    /// A train moving over rails (`MOB_RAIL`).
    Rail,
}

impl Sector {
    /// Current quality of one infrastructure kind, 0-100%.
    pub fn infra(&self, kind: crate::infra::Infra) -> u8 {
        match kind {
            crate::infra::Infra::Road => self.road,
            crate::infra::Infra::Rail => self.rail,
            crate::infra::Infra::Defense => self.defense,
        }
    }

    /// Set the quality of one infrastructure kind.
    pub fn set_infra(&mut self, kind: crate::infra::Infra, value: u8) {
        match kind {
            crate::infra::Infra::Road => self.road = value,
            crate::infra::Infra::Rail => self.rail = value,
            crate::infra::Infra::Defense => self.defense = value,
        }
    }

    /// True if trains may enter: rail infrastructure enabled and this sector
    /// has a rail rating.  ref: SCT_HAS_RAIL with opt_RAILWAYS off
    pub fn has_rail(&self) -> bool {
        crate::infra::Infra::Rail.enabled() && self.rail != 0
    }

    /// The sector's defensive value: the defence factor when that
    /// infrastructure is enabled, otherwise plain efficiency.
    /// ref: SCT_DEFENSE(sp) in sect.h
    pub fn defense_value(&self) -> i8 {
        crate::infra::sect_defense(self.effic, self.defense)
    }

    /// Mobility cost of entering this sector, or -1.0 if it cannot be entered.
    ///
    /// Direct port of `sector_mcost()` from src/lib/common/move.c:
    /// terrain cost interpolates linearly in efficiency between `mob0` (0%)
    /// and `mob1` (100%); a road then cuts the cost by up to 90%, and rails
    /// cut it by up to 99% but only for trains.  A sector that changed hands
    /// and has no mobility left costs an extra 0.2, which slows units down in
    /// freshly captured ground.
    pub fn mcost(&self, mobtype: MobType) -> f64 {
        let d = crate::sector_chr::SectorChr::for_type(self.sector_type);

        // Negative base means the terrain type can't be entered at all
        // (sea, sanctuary, wasteland).
        let mut base = d.mob0 as f64;
        if base < 0.0 {
            return -1.0;
        }

        // Linear function in eff: mob0 at 0%, mob1 at 100%.
        base += (d.mob1 as f64 - base) * self.effic as f64 / 100.0;
        if base < 0.0 {
            base = 0.0;
        }

        let cost = match mobtype {
            MobType::Move | MobType::March => {
                // Linear function in road: base at 0%, base/10 at 100%.
                let mut cost = base;
                if crate::infra::Infra::Road.enabled() {
                    cost -= base * 0.009 * self.road as f64;
                }
                cost
            }
            MobType::Rail => {
                // `rail` is unsigned, so "no rail" is exactly zero.
                if !crate::infra::Infra::Rail.enabled() || self.rail == 0 {
                    return -1.0;
                }
                // Linear function in rail: base at 0%, base/100 at 100%.
                base - base * 0.0099 * self.rail as f64
            }
        };
        let cost = if cost < 0.0 { 0.0 } else { cost };

        // Sector mobility spending has a much lower floor than marching, and
        // never picks up the newly-captured penalty.
        if mobtype == MobType::Move {
            return cost.max(0.001);
        }
        if self.own != self.old_own && self.mobil <= 0 {
            // Slow down land units in newly taken sectors.
            return cost + 0.2;
        }
        cost.max(0.02)
    }
}


/// One distribute entry (direction + threshold).  ref: struct diststr in sect.h
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct DistEntry {
    pub path: u8,
    pub threshold: i16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commodity::Inventory;

    fn sect(t: SectorType, effic: i8) -> Sector {
        Sector { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0,
            sector_type: t, effic, mobil: 50,
            off: false, loyal: 0, road: 0, rail: 0, defense: 0,
            terr: [0; 4], dterr: 0, dist_x: 0, dist_y: 0,
            avail: 0, flags: 0, elev: 0, work: 100, coastal: false,
            new_type: t, min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0,
            old_own: 1, che: 0, che_target: 0,
            items: Inventory::zero(), del: [DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        }
    }

    #[test]
    fn impassable_terrain_costs_minus_one() {
        for t in [SectorType::Sea, SectorType::Sanctuary, SectorType::Wasteland] {
            assert_eq!(sect(t, 100).mcost(MobType::March), -1.0, "{t:?}");
        }
    }

    #[test]
    fn efficiency_lowers_cost_toward_mob1() {
        // A city runs 0.4 at 0% down to 0.2 at 100%.
        assert!((sect(SectorType::Capital, 0).mcost(MobType::March) - 0.4).abs() < 1e-6);
        assert!((sect(SectorType::Capital, 50).mcost(MobType::March) - 0.3).abs() < 1e-6);
        assert!((sect(SectorType::Capital, 100).mcost(MobType::March) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn road_cuts_cost_up_to_ninety_percent() {
        let mut s = sect(SectorType::Capital, 100);
        let bare = s.mcost(MobType::March);
        s.road = 50;
        let half = s.mcost(MobType::March);
        s.road = 100;
        let paved = s.mcost(MobType::March);
        assert!((bare - 0.2).abs() < 1e-6);
        assert!((half - 0.11).abs() < 1e-6);
        // A first-class road leaves only a tenth of the cost, at the floor.
        assert!((paved - 0.02).abs() < 1e-6);
    }

    #[test]
    fn rails_only_help_trains() {
        let mut s = sect(SectorType::Capital, 100);
        s.rail = 100;
        // Marching ignores the rail rating.
        assert!((s.mcost(MobType::March) - 0.2).abs() < 1e-6);
        // A train gets a 99% cut, held up to the marching floor.
        assert!((s.mcost(MobType::Rail) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn train_cannot_enter_sector_without_rails() {
        let s = sect(SectorType::Capital, 100);
        assert_eq!(s.mcost(MobType::Rail), -1.0);
        assert!(!s.has_rail());
    }

    #[test]
    fn newly_captured_ground_slows_marching_only() {
        let mut s = sect(SectorType::Capital, 100);
        s.old_own = 2;   // taken from someone else
        s.mobil = 0;     // and not yet pacified
        assert!((s.mcost(MobType::March) - 0.4).abs() < 1e-6);
        // Spending sector mobility never pays the occupation penalty.
        assert!((s.mcost(MobType::Move) - 0.2).abs() < 1e-6);
    }

    #[test]
    fn highway_is_cheap_but_never_free() {
        // A finished highway interpolates to 0.0, then hits the floor.
        let s = sect(SectorType::Highway, 100);
        assert!((s.mcost(MobType::Move) - 0.001).abs() < 1e-6);
        assert!((s.mcost(MobType::March) - 0.02).abs() < 1e-6);
    }

    #[test]
    fn defense_value_follows_infrastructure_flag() {
        let mut s = sect(SectorType::Capital, 73);
        s.defense = 40;
        // The defence factor ships disabled, so efficiency still rules.
        assert_eq!(s.defense_value(), 73);
    }
}


#[cfg(test)]
mod item_max_tests {
    use super::*;
    use crate::commodity::{Inventory, Item, ITEM_MAX};

    #[test]
    fn warehouse_holds_more() {
        let mut s = Sector { seqno: Default::default(),
            uid: 0, own: 1, x: 0, y: 0, sector_type: SectorType::Warehouse,
            effic: 100, mobil: 0, off: false, loyal: 0, terr: [0; 4], dterr: 0,
            dist_x: 0, dist_y: 0, avail: 0, flags: 0, elev: 0, work: 100,
            coastal: false, new_type: SectorType::Warehouse, min: 0, gmin: 0,
            fertil: 0, oil: 0, uran: 0, old_own: 1, che: 0, che_target: 0,
            road: 0, rail: 0, defense: 0, items: Inventory::zero(),
            del: [DistEntry::default(); 26], mines: 0, pstage: 0, ptime: 0,
            fallout: 0,
        };
        s.items.set(Item::Iron, 30000);
        assert_eq!(s.item_room(Item::Iron), warehouse_item_max() - 30000);
        s.sector_type = SectorType::Mine;
        assert_eq!(s.item_max(), ITEM_MAX);
        assert_eq!(s.item_room(Item::Iron), 0);
    }
}
