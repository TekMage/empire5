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
// Ported from: include/sect.h (struct sctintrins), src/lib/global/infra.config

//! Sector infrastructure characteristics (`intrchr[]`).
//!
//! Each sector can carry three kinds of improvement, raised by the `improve`
//! command and read back here: a road network, a rail network and a defence
//! factor.  The numbers below are the shipped defaults from `infra.config`;
//! they describe what it costs to bring one sector to 100%.

/// Index into the infrastructure table.  ref: INT_ROAD / INT_RAIL / INT_DEF
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Infra {
    /// `sct_road` — road network.
    Road = 0,
    /// `sct_rail` — rail network.
    Rail = 1,
    /// `sct_defense` — defence factor.
    Defense = 2,
}

/// What one kind of infrastructure costs, and whether the game uses it.
/// ref: struct sctintrins in sect.h
#[derive(Debug, Clone, Copy)]
pub struct InfraChr {
    /// Display name (`in_name`).
    pub name: &'static str,
    /// Light construction materials for 100% (`in_mat[I_LCM]`).
    pub lcm: i16,
    /// Heavy construction materials for 100% (`in_mat[I_HCM]`).
    pub hcm: i16,
    /// Mobility to build 100% (`in_bmobil`).
    pub bmobil: i16,
    /// Dollars to build 100% (`in_cost`).
    pub cost: i32,
    /// Whether this infrastructure exists in the game (`in_enable`).
    pub enabled: bool,
}

/// Mirrors infra.config row order (road, rail, defense).  The defence factor
/// ships disabled, so `SCT_DEFENSE` falls back to sector efficiency.
const INFRACHR: &[InfraChr] = &[
    InfraChr { name: "road network",   lcm: 200, hcm: 200, bmobil: 100, cost: 200, enabled: true },
    InfraChr { name: "rail network",   lcm: 100, hcm: 100, bmobil: 100, cost: 100, enabled: true },
    InfraChr { name: "defense factor", lcm: 100, hcm: 100, bmobil: 100, cost: 100, enabled: false },
];

impl Infra {
    /// Characteristics for this infrastructure kind.
    pub fn chr(self) -> &'static InfraChr {
        &INFRACHR[self as usize]
    }

    /// Whether this kind exists in the current game.  ref: intrchr[..].in_enable
    pub fn enabled(self) -> bool {
        self.chr().enabled
    }

    /// The whole table, in `infra.config` row order.
    pub fn all() -> &'static [InfraChr] {
        INFRACHR
    }
}

/// `opt_RAILWAYS`: the alternative railway model, where rail is a sector type
/// rather than a `sct_rail` rating.  It is off by default and not implemented
/// here, so rail always means the `sct_rail` infrastructure rating.  When this
/// is false, `SCT_HAS_RAIL(sp)` reduces to "rail infrastructure enabled and
/// sct_rail != 0".
pub const OPT_RAILWAYS: bool = false;

/// `SCT_DEFENSE(sp)` — the sector's effective defensive value.  With the
/// defence factor disabled (the shipped default) this is plain efficiency.
pub fn sect_defense(effic: i8, defense: u8) -> i8 {
    if Infra::Defense.enabled() {
        defense.min(i8::MAX as u8) as i8
    } else {
        effic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_infra_config_defaults() {
        assert_eq!(Infra::Road.chr().lcm, 200);
        assert_eq!(Infra::Road.chr().hcm, 200);
        assert_eq!(Infra::Road.chr().cost, 200);
        assert_eq!(Infra::Rail.chr().lcm, 100);
        assert_eq!(Infra::Rail.chr().cost, 100);
        // Roads and rails ship enabled; the defence factor does not.
        assert!(Infra::Road.enabled());
        assert!(Infra::Rail.enabled());
        assert!(!Infra::Defense.enabled());
    }

    #[test]
    fn defense_falls_back_to_efficiency_when_disabled() {
        assert_eq!(sect_defense(73, 40), 73);
    }
}
