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
// Ported from: src/lib/common/btu.c, influx() in src/lib/common/nat.c,
// the BTU check in dispatch() (src/lib/player/dispatch.c) and the c_cost
// column of player_coms[] (src/lib/player/empmod.c)

// Bureaucratic Time Units.
//
// A nation's capital makes BTUs in real time; commands spend them.  4.4.1
// grants the BTUs earned since the last grant when a player logs in and
// at every update.  This server also grants them before every command, so
// a player who stays logged in sees them come in; the total is the same,
// because what is granted is always the whole ETUs elapsed since the last
// grant.  One ETU lasts update_interval_secs / etu_per_update seconds.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

use empire_config::Config;
use empire_db::{nations, sectors, Db, DbResult};
use empire_types::commodity::Item;
use empire_types::nation::{NatStatus, Nation};
use empire_types::sector::{Sector, SectorType};

/// Round `v` up or down at random, in proportion to its fraction.
/// ref: roundavg()
fn roundavg(v: f64, rng: &mut impl Rng) -> i32 {
    let base = v.floor();
    let frac = v - base;
    base as i32 + i32::from(rng.gen::<f64>() < frac)
}

/// Seconds in one Empire Time Unit.
pub fn etu_secs(cfg: &Config) -> i64 {
    let per = cfg.game.etu_per_update.max(1) as i64;
    (cfg.update.update_interval_secs as i64 / per).max(1)
}

/// BTUs the capital `cap` makes in `etu` ETUs.  ref: accrued_btus()
pub fn accrued_btus(cap: &Sector, etu: i64, rate: f64, rng: &mut impl Rng) -> i32 {
    let eff = match cap.sector_type {
        SectorType::Capital | SectorType::Sanctuary => cap.effic as f64,
        SectorType::Mountain => 0.0,
        _ => return 0,
    };
    let eff = (eff * cap.work as f64 / 100.0).max(0.5);
    let civ = (cap.items.get(Item::Civil) as f64).min(1000.0);
    // Cap the product before converting: a nation away for months would
    // otherwise overflow i32 (the result is capped at max_btus anyway).
    roundavg((etu as f64 * civ * eff * rate).min(1.0e9), rng)
}

/// Is the nation without a working capital?  ref: influx()
pub fn influx(nat: &Nation, cap: Option<&Sector>) -> bool {
    match cap {
        None => true,
        Some(s) => {
            s.own != nat.cnum
                || !matches!(
                    s.sector_type,
                    SectorType::Capital | SectorType::Mountain | SectorType::Sanctuary
                )
        }
    }
}

/// Grant `nat` the BTUs its capital made up to `now` (unix seconds).
/// ref: grant_btus()
pub fn grant(nat: &mut Nation, cap: Option<&Sector>, cfg: &Config, now: i64, rng: &mut impl Rng) {
    let max = cfg.game.max_btus;
    if nat.btu_tick <= 0 || nat.btu_tick > now {
        // Never granted (or the clock went backwards): start counting now.
        nat.btu_tick = now;
    }
    let secs = etu_secs(cfg);
    let etus = (now - nat.btu_tick) / secs;
    nat.btu_tick += etus * secs;

    if etus > 0 && nat.status >= NatStatus::Active && !influx(nat, cap) {
        let delta = accrued_btus(cap.expect("influx checked the capital"), etus, cfg.game.btu_build_rate, rng);
        nat.btu = if delta as i64 + nat.btu as i64 > max as i64 { max } else { nat.btu + delta };
    }
    if matches!(nat.status, NatStatus::Visitor | NatStatus::Deity) {
        nat.btu = max;
    }
}

/// Load nation `cnum`, grant its BTUs up to now and store them.  Returns
/// the nation with its new balance.
pub async fn grant_btus(db: &Db, cfg: &Config, cnum: u8) -> DbResult<Option<Nation>> {
    let Some(mut nat) = nations::get_by_cnum(db, cnum).await? else { return Ok(None) };
    let cap = sectors::get_at(db, nat.xcap, nat.ycap).await?;
    let now = chrono::Utc::now().timestamp();
    let mut rng = StdRng::from_entropy();
    let (old_btu, old_tick) = (nat.btu, nat.btu_tick);
    grant(&mut nat, cap.as_ref(), cfg, now, &mut rng);
    if (nat.btu, nat.btu_tick) != (old_btu, old_tick) {
        nations::set_btu(db, cnum, nat.btu, nat.btu_tick).await?;
    }
    Ok(Some(nat))
}

/// Grant every nation its BTUs (at the update).  ref: the grant_btus()
/// loop in prod_nat()
pub async fn grant_all(db: &Db, cfg: &Config) -> DbResult<()> {
    for n in nations::get_all(db).await? {
        if n.status != NatStatus::Unused {
            grant_btus(db, cfg, n.cnum).await?;
        }
    }
    Ok(())
}

/// What a command costs in BTUs, by the name typed (aliases included).
/// The 4.4.1 costs from player_coms[]; commands not listed are free.
pub fn btu_cost(cmd: &str) -> i32 {
    match cmd {
        // 1 BTU
        "budget" | "budg" | "build" | "buil" | "buy" | "deliver" | "deli"
        | "demobilize" | "demo" | "labor" | "labo" | "designate" | "desi" | "des"
        | "distribute" | "dist" | "drop" | "explore" | "expl" | "fire"
        | "improve" | "impr" | "lload" | "llook" | "llookout" | "load"
        | "look" | "lookout" | "lradar" | "lunload" | "march" | "move" | "mov"
        | "navigate" | "nav" | "radar" | "rada" | "sradar" | "satellite" | "sat"
        | "sell" | "sonar" | "sona" | "start" | "star" | "stop" | "supply"
        | "tend" | "threshold" | "thre" | "thresh" | "trade" | "trad"
        | "unload" | "unlo" | "work" | "loan" => 1,
        // 2 BTUs
        "bomb" | "declare" | "decl" | "enlist" | "enli" | "fly" | "lmine"
        | "mine" | "mission" | "miss" | "scrap" => 2,
        // 3 BTUs
        "assault" | "assa" | "attack" | "atta" | "board" | "boar"
        | "launch" | "lnch" | "paradrop" | "recon" | "sweep"
        | "torpedo" | "torp" => 3,
        // 5 BTUs
        "scuttle" => 5,
        _ => 0,
    }
}

/// Is `output` a usage message?  4.4.1 charges nothing for a command that
/// fails on its syntax (RET_SYN), but does charge one that runs and fails.
pub fn is_usage(output: &str) -> bool {
    output.lines().any(|l| {
        l.split_once(' ')
            .is_some_and(|(_, text)| text.trim_start().starts_with("Usage"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use empire_types::nation::NatFlags;

    fn nation(status: NatStatus, btu: i32, tick: i64) -> Nation {
        Nation {
            uid: 3, cnum: 3, status, flags: NatFlags::empty(),
            name: "T".into(), representative: String::new(),
            host_addr: String::new(), user_id: String::new(),
            xcap: 0, ycap: 0, xorg: 0, yorg: 0, money: 0, reserve: 0,
            tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
            login_count: 0, tele_cnt: 0, ann_cnt: 0, last_ann_read: 0,
            passwd_hash: String::new(), last_login: 0, last_logout: 0,
            news_time: 0, btu, btu_tick: tick, timeused: 0,
        }
    }

    fn capital(t: SectorType, own: u8, effic: i8, work: u8, civ: i16) -> Sector {
        let mut s = Sector { seqno: Default::default(),
            uid: 0, own, x: 0, y: 0,
            sector_type: t, effic, mobil: 0,
            off: false, loyal: 0, terr: [0; 4], dterr: 0,
            dist_x: 0, dist_y: 0, avail: 0, flags: 0, elev: 0,
            work, coastal: false, new_type: t,
            min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0,
            old_own: own, che: 0, che_target: 0,
            road: 0, rail: 0, defense: 0,
            items: empire_types::commodity::Inventory::zero(),
            del: [empire_types::sector::DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        };
        s.items.set(Item::Civil, civ);
        s
    }

    fn cfg() -> Config {
        // 3600 s / 60 ETU: one ETU a minute.
        Config::default()
    }

    #[test]
    fn capital_makes_btus_per_etu() {
        let mut rng = StdRng::seed_from_u64(1);
        // 100% capital, 100% work, 500 civs: 500 * 100 * 0.0012 = 60 per ETU.
        let cap = capital(SectorType::Capital, 3, 100, 100, 500);
        assert_eq!(accrued_btus(&cap, 1, 0.0012, &mut rng), 60);
        // Civilians past 1000 don't help.
        let big = capital(SectorType::Capital, 3, 100, 100, 5000);
        assert_eq!(accrued_btus(&big, 1, 0.0012, &mut rng), 120);
        // A mountain capital works at 0.5%: 500 * 0.5 * 0.0012 * 10 ETU = 3.
        let mtn = capital(SectorType::Mountain, 3, 100, 100, 500);
        assert_eq!(accrued_btus(&mtn, 10, 0.0012, &mut rng), 3);
        // Anything else makes nothing.
        let farm = capital(SectorType::Agri, 3, 100, 100, 500);
        assert_eq!(accrued_btus(&farm, 10, 0.0012, &mut rng), 0);
    }

    #[test]
    fn grant_counts_whole_etus_and_caps() {
        let mut rng = StdRng::seed_from_u64(1);
        let cfg = cfg();
        let cap = capital(SectorType::Capital, 3, 100, 100, 100); // 12 per ETU
        let mut n = nation(NatStatus::Active, 0, 1_000);
        // 150 s = 2 whole ETUs; the extra 30 s carry over.
        grant(&mut n, Some(&cap), &cfg, 1_150, &mut rng);
        assert_eq!(n.btu, 24);
        assert_eq!(n.btu_tick, 1_120);
        // A day away fills to the cap and no further.
        grant(&mut n, Some(&cap), &cfg, 1_120 + 86_400, &mut rng);
        assert_eq!(n.btu, 640);
    }

    #[test]
    fn no_capital_no_btus() {
        let mut rng = StdRng::seed_from_u64(1);
        let cfg = cfg();
        let lost = capital(SectorType::Capital, 9, 100, 100, 1000); // someone else's now
        let mut n = nation(NatStatus::Active, 5, 1_000);
        grant(&mut n, Some(&lost), &cfg, 10_000, &mut rng);
        assert_eq!(n.btu, 5);
        // Time still passes: retaking the capital doesn't pay for the gap.
        assert_eq!(n.btu_tick, 10_000);
        // Sanctuary nations don't earn either (4.4.1: status >= ACTIVE).
        let ours = capital(SectorType::Capital, 3, 100, 100, 1000);
        let mut s = nation(NatStatus::Sanct, 7, 1_000);
        grant(&mut s, Some(&ours), &cfg, 10_000, &mut rng);
        assert_eq!(s.btu, 7);
    }

    #[test]
    fn deities_are_always_full() {
        let mut rng = StdRng::seed_from_u64(1);
        let mut d = nation(NatStatus::Deity, -50, 1_000);
        grant(&mut d, None, &cfg(), 1_001, &mut rng);
        assert_eq!(d.btu, 640);
    }

    #[test]
    fn first_grant_starts_the_clock() {
        let mut rng = StdRng::seed_from_u64(1);
        let cap = capital(SectorType::Capital, 3, 100, 100, 1000);
        let mut n = nation(NatStatus::Active, 100, 0);
        grant(&mut n, Some(&cap), &cfg(), 50_000, &mut rng);
        assert_eq!((n.btu, n.btu_tick), (100, 50_000));
    }

    #[test]
    fn costs_and_usage() {
        assert_eq!(btu_cost("paradrop"), 3);
        assert_eq!(btu_cost("des"), 1);
        assert_eq!(btu_cost("scuttle"), 5);
        assert_eq!(btu_cost("map"), 0);
        assert!(is_usage("a Usage: paradrop <planes> <escorts> <ap-sect> <path|dest>\n"));
        assert!(!is_usage("1 LZ is -32,-8\na You are not at war with them.\n"));
    }
}
