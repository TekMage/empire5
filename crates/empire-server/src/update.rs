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
// Ported from: src/server/update.c, src/lib/update/main.c,
//              src/lib/update/mobility.c, src/lib/update/populace.c,
//              src/lib/update/prepare.c, src/lib/update/produce.c,
//              src/lib/update/nat.c, src/lib/update/age.c
// Known contributors to the original:
//    Dave Pare, 1986, 1994
//    Steve McClure, 1996-1999
//    Doug Hay, 1998
//    Ron Koenderink, 2005
//    Markus Armbruster, 2004-2021

// Update engine — runs the full ETU tick under the exclusive write lock.
//
// Sequence (mirrors update_main() in src/lib/update/main.c):
//
//   1. journal_update
//   2. init per-nation budget (money, level counters, civ counts)
//   3. prepare_sects  (tax, bank income, pay reserve, feed, populace)
//   4. produce_sect   (sector production)
//   5. finish_sects   (avail rollover)
//   6. prod_ship/plane/land (repair/build units — must run before #7:
//      prod_nat is what writes the budget balance into Nation.money, and
//      real 4.4.1 runs prod_ship/plane/land before prod_nat for the same
//      reason, so these costs are counted before the treasury is finalized)
//   7. prod_nat       (tech/res/edu/hap accumulation, writes nat.money)
//   8. age_levels     (tech/res decay, best-tech floor)
//   9. mob_inc_all    (mobility accrual for all game objects)
//
// Simplification vs. 4.4.1: the reference does two prod_ship/plane/land
// passes (a maintenance pass, then produce_sect, then a build pass) — this
// port does a single combined pass after produce_sect instead.

use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, RwLock};
use tokio::time;
use tracing::{debug, info, warn};

use chrono::{Local, Duration as ChronoDuration};
use empire_config::{Config, UpdateConfig, UpdateRates};
use empire_types::commodity::Item;
use empire_types::coords::{Coord, NatId};
use empire_types::item_chr::ItemChr;
use empire_types::nation::NatStatus;
use empire_types::product_chr::{NatLevel, ProductChr, Resource};
use empire_types::sector::{MobType, SectorType};
use empire_types::sector_chr::{SectorChr, PRD_NONE};
use empire_types::ship_chr::{ShipChr, ShipChrFlags};
use empire_types::plane_chr::PlaneChr;
use empire_types::land_chr::LandChr;
use empire_types::MAX_NATIONS;

pub(crate) mod oilops;

use crate::journal::Journal;
use crate::subs::revolt;
use rand::SeedableRng;
use crate::state::GameState;

/// True while the update waits for running commands to finish.  A command
/// waiting for a player's answer takes it as "no" and finishes.
pub static UPDATE_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

// ── Item iteration helper ─────────────────────────────────────────────────────

const ALL_ITEMS: [Item; Item::COUNT] = [
    Item::Civil, Item::Milit, Item::Shell, Item::Gun,   Item::Petrol,
    Item::Iron,  Item::Dust,  Item::Bar,   Item::Food,  Item::Oil,
    Item::Lcm,   Item::Hcm,   Item::Uw,    Item::Rad,
];

// ── Direction table & coordinate helpers ─────────────────────────────────────
//
// Mirrors diroff[] in include/dir.h.  Index = direction (0=center, 1-6=hex
// neighbors, 7=dist-center marker for delivery/distribution).

const DIROFF: [(Coord, Coord); 8] = [
    (0, 0),   // 0 — stop / no-move
    (1, -1),  // 1 — NE
    (2, 0),   // 2 — E
    (1, 1),   // 3 — SE
    (-1, 1),  // 4 — SW
    (-2, 0),  // 5 — W
    (-1, -1), // 6 — NW
    (0, 0),   // 7 — distribute-center (not a hex direction)
];

fn wrap_coord(v: i16, max: i32) -> i16 {
    ((v as i32).rem_euclid(max)) as i16
}

fn neighbor_xy(x: Coord, y: Coord, dir: u8, wx: i32, wy: i32) -> (Coord, Coord) {
    let (dx, dy) = DIROFF[dir as usize & 7];
    (wrap_coord(x + dx, wx), wrap_coord(y + dy, wy))
}

// ── Delivery/distribution movement constants ──────────────────────────────────
const DELIVER_BONUS: f64 = 4.0;
const DIST_BONUS: f64    = 10.0;
const ITEM_MAX: i16      = 9999;

// ── Budget (per-nation accounting for one tick) ───────────────────────────────
//
// Mirrors `struct budget` in include/update.h

#[derive(Debug, Default, Clone)]
pub struct BudgetItem {
    pub count: i64,
    pub money: f64,
}

/// Index into `Budget::bm` — mirrors `bm_name[]` in budg.c exactly, in the
/// same display order the real budget report uses.
pub mod bm_idx {
    pub const SHIP_BUILD:   usize = 0;
    pub const SHIP_MAINT:   usize = 1;
    pub const PLANE_BUILD:  usize = 2;
    pub const PLANE_MAINT:  usize = 3;
    pub const UNIT_BUILD:   usize = 4;
    pub const UNIT_MAINT:   usize = 5;
    pub const SECTOR_BUILD: usize = 6;
    pub const SECTOR_MAINT: usize = 7;
    pub const COUNT: usize = 8;
}

/// Sized to cover every `SectorType` discriminant (highest is BridgeTower =
/// 33) — indexed directly by `sector_type as usize`.
pub const SECTOR_TYPE_SLOTS: usize = 34;

#[derive(Debug, Clone)]
pub struct Budget {
    /// Money at start of tick (for delta reporting).
    pub start_money: f64,
    /// Running money balance (taxes in, maintenance out).
    pub money: f64,
    /// Total old-owner civilians (used for hap/edu denominator).
    pub oldowned_civs: i64,
    /// Per-level production accumulator (indexed by NatLevel as usize).
    pub level: [f64; 4],
    // Budget line items
    pub civ:   BudgetItem,
    pub mil:   BudgetItem,
    pub uw:    BudgetItem,
    pub bars:  BudgetItem,
    /// Ship/plane/unit/sector building & maintenance costs — see `bm_idx`.
    /// `count` isn't used for these buckets (real budg.c prints "N ships"
    /// etc. from a separately-tracked count elsewhere); only `.money` is
    /// populated. Mirrors `struct budget`'s `bm[BUDG_BLD_MAX+1]` in
    /// include/update.h.
    pub bm: [BudgetItem; bm_idx::COUNT],
    /// Per-sector-type production: `count` = units produced, `money` =
    /// cost (negative). Indexed by `SectorType as usize`. Mirrors
    /// `struct budget`'s `prod[]` in include/update.h.
    pub prod: [BudgetItem; SECTOR_TYPE_SLOTS],
}

impl Default for Budget {
    // Manual impl: std doesn't provide `[T; N]: Default` for N > 32, and
    // SECTOR_TYPE_SLOTS (34) exceeds that.
    fn default() -> Self {
        Budget {
            start_money: 0.0,
            money: 0.0,
            oldowned_civs: 0,
            level: [0.0; 4],
            civ: BudgetItem::default(),
            mil: BudgetItem::default(),
            uw: BudgetItem::default(),
            bars: BudgetItem::default(),
            bm: Default::default(),
            prod: std::array::from_fn(|_| BudgetItem::default()),
        }
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Run the update loop indefinitely.  Called as a Tokio task from main.
///
/// If `config.server.schedule_file` exists, update times are read from it
/// (port of `rdsched.c` via `empire_config::rdsched`).  Otherwise the loop
/// falls back to the fixed `update_interval_secs` interval.
pub async fn run_update_loop(
    state: Arc<RwLock<GameState>>,
    cfg: UpdateConfig,
    journal: Arc<Journal>,
    config: Arc<Config>,
    updates_enabled: Arc<AtomicBool>,
    force_update: Arc<Notify>,
    next_update_at: Arc<AtomicU64>,
) {
    let fallback_secs = cfg.update_interval_secs.max(60);
    info!(fallback_secs, "Update engine started");

    loop {
        // ── Determine how long to sleep until the next update ────────────────
        let sleep_dur = next_update_sleep(&config, fallback_secs);
        let wake_at = SystemTime::now()
            .duration_since(UNIX_EPOCH).unwrap_or_default()
            .as_secs() + sleep_dur.as_secs();
        next_update_at.store(wake_at, Ordering::Relaxed);
        info!(sleep_secs = sleep_dur.as_secs(), "Next update scheduled");

        // Sleep until the scheduled time OR a force-update signal arrives.
        tokio::select! {
            _ = time::sleep(sleep_dur) => {}
            _ = force_update.notified() => {
                info!("Force-update requested - running tick now");
            }
        }

        // ── Check if updates are enabled ─────────────────────────────────────
        if !updates_enabled.load(Ordering::Relaxed) {
            info!("Updates disabled - skipping tick");
            continue;
        }

        // ── Run the update under the exclusive write lock ────────────────────
        // Commands waiting on a player's answer give up, so they don't
        // hold the update off.
        UPDATE_PENDING.store(true, Ordering::SeqCst);
        let mut gs = state.write().await;
        UPDATE_PENDING.store(false, Ordering::SeqCst);
        gs.update_number += 1;
        let tick = gs.update_number;
        let etu = config.game.etu_per_update;

        info!(tick, etu, "Update tick starting");
        journal.update(tick);

        if let Err(e) = update_main(&mut gs, etu, &config).await {
            warn!(tick, error = %e, "Update tick error");
        }

        info!(tick, "Update tick complete");
        drop(gs);
    }
}

/// Return how long to sleep before the next update.
///
/// Reads the schedule file if it exists and is parseable.  Falls back to
/// `fallback_secs` when the file is absent, empty, or cannot be parsed.
fn next_update_sleep(config: &Config, fallback_secs: u64) -> Duration {
    let sched_path = &config.server.schedule_file;
    if sched_path.as_os_str().is_empty() || !sched_path.exists() {
        return Duration::from_secs(fallback_secs);
    }

    // Need at least 30 s lead time so we don't race the previous update tick.
    let now   = Local::now();
    let after = now + ChronoDuration::seconds(30);
    // anchor: current time rounded up to the next minute (C convention)
    let anchor = {
        let secs = now.timestamp();
        let rounded = (secs + 59) / 60 * 60;
        match chrono::DateTime::from_timestamp(rounded, 0) {
            Some(utc) => utc.with_timezone(&Local),
            None => now,
        }
    };

    match empire_config::rdsched::read_schedule(sched_path, after, anchor, 16) {
        Ok(sched) if !sched.is_empty() => {
            let next = sched[0];
            let remaining = (next - now).to_std().unwrap_or(Duration::from_secs(fallback_secs));
            info!(
                next_update = %next.format("%Y-%m-%d %H:%M:%S"),
                secs = remaining.as_secs(),
                "Schedule file: next update"
            );
            remaining
        }
        Ok(_) => {
            warn!(path = %sched_path.display(), "Schedule file has no upcoming updates - using fallback interval");
            Duration::from_secs(fallback_secs)
        }
        Err(e) => {
            warn!(path = %sched_path.display(), error = %e, "Cannot read schedule file - using fallback interval");
            Duration::from_secs(fallback_secs)
        }
    }
}

async fn update_main(
    gs: &mut GameState,
    etu: i32,
    config: &Config,
) -> Result<(), empire_db::DbError> {
    let rates   = &config.rates;
    let world_x = config.game.world_x;
    let world_y = config.game.world_y;
    let verbose = config.update.verbose_update;

    // 0. BTUs earned since each nation's last grant, from its capital as
    // it stood over that time.  ref: grant_btus() in prod_nat()
    crate::subs::btu::grant_all(&gs.db, config).await?;

    // 1. Load all active nations into local budget array
    let nations = empire_db::nations::get_all(&gs.db).await?;
    let mut budgets: Vec<Budget> = vec![Budget::default(); MAX_NATIONS + 1];

    for nat in &nations {
        if nat.status < NatStatus::Active { continue; }
        let b = &mut budgets[nat.cnum as usize];
        b.start_money = nat.money as f64;
        b.money       = nat.money as f64;
    }

    let mut sectors    = empire_db::sectors::get_all(&gs.db).await?;
    let mut ships      = empire_db::ships::get_all(&gs.db).await?;
    let mut planes     = empire_db::planes::get_all(&gs.db).await?;
    let mut land_units = empire_db::land_units::get_all(&gs.db).await?;
    let coord_map: HashMap<(Coord, Coord), usize> = sectors.iter().enumerate()
        .map(|(i, s)| ((s.x, s.y), i))
        .collect();

    // 2a. guerrilla + populace (prepare.c, real updates only): che fight,
    // unhappy nations lose their civilians' loyalty, sectors revolt.
    let mut revolt_ctx = revolt::RevoltCtx::new(&nations, world_x, world_y);
    {
        let mut rng = rand::rngs::StdRng::from_entropy();
        for i in 0..sectors.len() {
            let dchr = SectorChr::for_type(sectors[i].sector_type);
            if dchr.is_water || dchr.is_sanct { continue; }
            revolt::guerrilla(i, &mut sectors, &coord_map, &mut land_units,
                              &mut planes, &mut revolt_ctx, &mut rng);
            revolt::populace(&mut sectors[i], etu, &mut revolt_ctx, &mut rng);
        }
    }
    let revolt_msgs = std::mem::take(&mut revolt_ctx.msgs);
    let revolt_news = std::mem::take(&mut revolt_ctx.news);
    drop(revolt_ctx);

    // 2b. Feed the people on ships and in land units.  4.4.1 does this
    // in prep_ships() and prep_lands(), before prepare_sects.
    let starved = feed_units(&mut ships, &mut land_units, etu, rates);
    for (to, lines) in starved {
        let body = format!("Starvation report\n{}\n", lines.join("\n"));
        if let Err(e) = empire_db::telegrams::send(&gs.db, to, 0, empire_db::telegrams::TEL_UPDATE, &body).await {
            warn!(cnum = to, error = %e, "Failed to send starvation report");
        }
    }

    // 2c. prepare_sects — tax, bank income, pay reserve, feed population
    prepare_sects(&mut sectors, &mut budgets, &nations, etu, rates, verbose);
    for nat in &nations {
        if nat.status < NatStatus::Active { continue; }
        pay_reserve(nat, &mut budgets[nat.cnum as usize], etu, rates);
    }
    pay_unit_workers(&ships, &land_units, &mut budgets, etu, rates);

    // 3. produce_sects — sector production cycle
    produce_sects(&mut sectors, &mut budgets, &nations, etu, rates, verbose);

    // 4. prod_ships/prod_planes/prod_land — repair/build units. Must run
    // BEFORE prod_nat (next step): prod_nat is what actually writes the
    // simulated budget balance into Nation.money before persistence, and
    // real 4.4.1's update loop (update/main.c) runs prod_ship/plane/land
    // before prod_nat for exactly this reason — otherwise these build and
    // repair costs get computed into the budget but silently never reach
    // the persisted treasury. (This was a real bug here until fixed: ships,
    // planes, and land units were growing/repairing for free against every
    // nation's treasury.)
    // upd_land(): happiness sets the floor land-unit morale recovers to.
    for l in land_units.iter_mut() {
        if l.own == 0 || l.effic <= 0 { continue; }
        if let Some(nat) = nations.iter().find(|n| n.cnum == l.own) {
            l.retreat = l.retreat.max(revolt::land_morale_floor(nat.happiness));
        }
    }
    prod_ships(&mut ships, &mut sectors, &mut budgets, etu, rates);
    ship_produce_ocean(&mut ships, &mut sectors, &budgets, &nations, etu, world_x, world_y);
    prod_planes(&mut planes, &mut sectors, &mut budgets, etu, rates);
    prod_land(&mut land_units, &mut sectors, &mut budgets, etu, rates);

    // Oil ferries: tankers on the ferry mission shuttle between their
    // platform and harbor on the mobility they have, before deliveries
    // and distribution so oil unloaded now moves inland this update.
    // Empire 5 addition; see update/oilops.rs.
    let ferry_report = {
        let mut fw = oilops::FerryWorld {
            db: &gs.db,
            sectors: &mut sectors,
            coord_map: &coord_map,
            ships: &mut ships,
            planes: &mut planes,
            land_units: &mut land_units,
            nations: &nations,
            world_x,
            world_y,
            etu,
            rates,
        };
        oilops::run_ferries(&mut fw).await
    };
    for (to, lines) in ferry_report {
        let body = format!("Oil ferry report\n{}\n", lines.join("\n"));
        if let Err(e) = empire_db::telegrams::send(&gs.db, to, 0, empire_db::telegrams::TEL_UPDATE, &body).await {
            warn!(cnum = to, error = %e, "Failed to send oil ferry report");
        }
    }

    // finish_sects — deliver to neighbours, distribute via dist centres,
    // then clamp avail rollover.  4.4.1 (update/main.c) runs this AFTER
    // the unit builds above, so ships, planes and units build only from
    // what was already in their sector; goods delivered or distributed
    // now arrive for the next update.
    do_deliver(&mut sectors, &coord_map, world_x, world_y, verbose);
    do_distribute(&mut sectors, &coord_map, world_x, world_y, verbose);
    finish_sects(&mut sectors, rates);

    // A stop lasts one update: 4.4.1 clears shp_off/pln_off/lnd_off in
    // upd_ship/upd_plane/upd_land and sct_off in finish_sects, after the
    // unit builds above have honoured them.
    for s in ships.iter_mut()      { s.off = false; }
    for p in planes.iter_mut()     { p.off = false; }
    for l in land_units.iter_mut() { l.off = false; }
    clear_sector_stops(&mut sectors);

    // 7. prod_nat — accumulate tech/res/edu/hap levels, write nat.money
    let mut nations_mut = nations.clone();
    prod_nat(&mut nations_mut, &mut budgets, etu, rates);

    // Utility workers walk off a nation that can't pay them.  Empire 5.
    for (to, n) in unpaid_workers_quit(&nations_mut, &mut sectors, &mut ships, &mut land_units) {
        let body = format!("Labor report\nYou couldn't pay your utility workers: all {n} have quit.\n");
        if let Err(e) = empire_db::telegrams::send(&gs.db, to, 0, empire_db::telegrams::TEL_UPDATE, &body).await {
            warn!(cnum = to, error = %e, "Failed to send labor report");
        }
    }

    // 8. age_levels — tech/res decay + best-tech floor
    age_levels(&mut nations_mut, etu, rates);

    // 9. mob_inc_all — mobility accrual
    mob_inc_all(&mut sectors, &mut ships, &mut planes, &mut land_units, etu, rates);

    // 10. Send per-nation update reports as TEL_UPDATE telegrams
    send_update_reports(&gs.db, &nations, &nations_mut, &budgets, &sectors, etu).await;
    send_domestic_reports(&gs.db, &revolt_msgs, &revolt_news).await;

    // 11. Persist everything back to DB
    for nat in &nations_mut {
        empire_db::nations::put(&gs.db, nat).await?;
    }
    for sec in &sectors {
        empire_db::sectors::put(&gs.db, sec).await?;
    }
    // Cargo before carriers: a carrier that is lost takes its cargo along.
    for pln in &planes {
        empire_db::planes::put(&gs.db, pln).await?;
    }
    for lnd in &land_units {
        empire_db::land_units::put(&gs.db, lnd).await?;
    }
    for shp in &ships {
        empire_db::ships::put(&gs.db, shp).await?;
    }

    Ok(())
}

// ── Update reports (wu.c / nat.c) ────────────────────────────────────────────

/// Deliver the unrest/guerrilla messages from the revolt pass: one update
/// telegram per nation (4.4.1 sends each line as its own), plus news.
async fn send_domestic_reports(
    db: &empire_db::Db,
    msgs: &[(NatId, String)],
    news: &[(NatId, NatId)],
) {
    use empire_db::telegrams;
    let mut by_nat: std::collections::BTreeMap<NatId, Vec<&str>> = Default::default();
    for (to, line) in msgs {
        by_nat.entry(*to).or_default().push(line);
    }
    for (to, lines) in by_nat {
        let body = format!("Domestic report\n{}\n", lines.join("\n"));
        if let Err(e) = telegrams::send(db, to, 0, telegrams::TEL_UPDATE, &body).await {
            warn!(cnum = to, error = %e, "Failed to send domestic report telegram");
        }
    }
    for &(actor, victim) in news {
        let verb = empire_types::news::NewsVerb::FreedomFight as u8;
        if let Err(e) = empire_db::news::add_news(db, actor, verb, victim, 1).await {
            warn!(error = %e, "Failed to record guerrilla news");
        }
    }
}

/// Generate and deliver per-nation update report telegrams.
/// Mirrors the wu()/typed_wu() calls scattered through the original update code.
async fn send_update_reports(
    db:          &empire_db::Db,
    old_nations: &[empire_types::nation::Nation],
    new_nations: &[empire_types::nation::Nation],
    budgets:     &[Budget],
    sectors:     &[empire_types::sector::Sector],
    etu:         i32,
) {
    use empire_db::telegrams;
    use empire_types::nation::NatStatus;
    use empire_types::commodity::Item;

    for nat in new_nations {
        if nat.status < NatStatus::Active { continue; }
        let own = nat.cnum as usize;
        let b   = &budgets[own];

        let old = match old_nations.iter().find(|n| n.cnum == nat.cnum) {
            Some(n) => n,
            None    => continue,
        };

        // Count this nation's sectors
        let my_sects: Vec<_> = sectors.iter().filter(|s| s.own == nat.cnum).collect();
        let total_civs: i64  = my_sects.iter().map(|s| s.items.get(Item::Civil) as i64).sum();
        let total_food: i64  = my_sects.iter().map(|s| s.items.get(Item::Food) as i64).sum();
        let total_dust: i64  = my_sects.iter().map(|s| s.items.get(Item::Dust) as i64).sum();

        // Money delta
        let money_delta = nat.money - old.money;
        let money_sign  = if money_delta >= 0 { "+" } else { "" };

        // Level deltas
        let dtech  = nat.tech     - old.tech;
        let dres   = nat.research - old.research;
        let dedu   = nat.education - old.education;
        let dhap   = nat.happiness - old.happiness;

        // Format the report
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_secs() as i64;
        let date_str = {
            use chrono::{Local, TimeZone};
            let dt = Local.timestamp_opt(now_ts, 0).single().unwrap_or_else(Local::now);
            format!("{}", dt.format("%a %b %e %T %Y"))
        };

        let report = format!(
            "Update Report for {} - {date_str}\n\
             ETUs this update: {etu}\n\
             \n\
             Population:    {total_civs:>8} civilians  ({nsect} sectors)\n\
             Food reserves: {total_food:>8}\n\
             Gold dust:     {total_dust:>8}\n\
             \n\
             Treasury: ${money:>10}  ({money_sign}{money_delta})\n\
             \n\
             Nation levels:\n\
               Technology.. {tech:>8.2}  ({dtech:+.2})\n\
               Research.... {res:>8.2}  ({dres:+.2})\n\
               Education... {edu:>8.2}  ({dedu:+.2})\n\
               Happiness... {hap:>8.2}  ({dhap:+.2})\n",
            nat.name,
            nsect   = my_sects.len(),
            money   = nat.money,
            tech    = nat.tech,
            res     = nat.research,
            edu     = nat.education,
            hap     = nat.happiness,
            dtech   = dtech,
            dres    = dres,
            dedu    = dedu,
            dhap    = dhap,
        );

        // Production summary from budget level accumulators
        let mut prod_lines = String::new();
        if b.level[empire_types::product_chr::NatLevel::Tech as usize] > 0.0 {
            prod_lines.push_str(&format!(
                "  Tech produced:     {:.2}\n",
                b.level[empire_types::product_chr::NatLevel::Tech as usize]
            ));
        }
        if b.level[empire_types::product_chr::NatLevel::Research as usize] > 0.0 {
            prod_lines.push_str(&format!(
                "  Research produced: {:.2}\n",
                b.level[empire_types::product_chr::NatLevel::Research as usize]
            ));
        }
        if b.level[empire_types::product_chr::NatLevel::Education as usize] > 0.0 {
            prod_lines.push_str(&format!(
                "  Education produced:{:.2}\n",
                b.level[empire_types::product_chr::NatLevel::Education as usize]
            ));
        }

        let full_report = if prod_lines.is_empty() {
            report
        } else {
            format!("{}\nProduction:\n{}", report.trim_end(), prod_lines)
        };

        if let Err(e) = telegrams::send(
            db, nat.cnum, 0, telegrams::TEL_UPDATE, &full_report,
        ).await {
            warn!(cnum = nat.cnum, error = %e, "Failed to send update report telegram");
        }
    }
}

// ── Ship production/repair (ship.c — shiprepair) ─────────────────────────────
//
// Ships in a friendly harbor gain efficiency each update.
// Mirrors shiprepair() in src/lib/update/ship.c.
//
// Algorithm (harbor case only):
//   wf     = etu * (ship.civ/2 + ship.mil/5)          (crew contribution)
//   avail  = wf + sect.avail * 100                     (total labor pool)
//   delta  = avail / shpchr.bwork                      (max % we can build)
//   delta  = min(delta, etu * ship_grow_scale)          (rate cap)
//   delta  = min(delta, 100 - ship.effic)              (remaining cap)
//   build  = get_materials(sect, lcm, hcm, delta)       (material limited)
//   wf    -= build * shpchr.bwork                      (crew used up first)
//   if wf < 0: sect.avail -= roundavg(-wf / 100)       (consume harbor avail)
//   ship.effic  += build
//   budget.money -= ship_grow_cost * build / 100

pub(crate) fn prod_ships(
    ships:   &mut [empire_types::ship::Ship],
    sectors: &mut [empire_types::sector::Sector],
    budgets: &mut [Budget],
    etu:     i32,
    rates:   &UpdateRates,
) {
    // Build a coord → sector index map for fast lookup
    let coord_map: std::collections::HashMap<(i16, i16), usize> = sectors
        .iter().enumerate()
        .map(|(i, s)| ((s.x, s.y), i))
        .collect();

    for ship in ships.iter_mut() {
        if ship.own == 0 || ship.off || ship.effic >= 100 { continue; }

        let Some(shpchr) = ShipChr::for_type(ship.ship_type as usize) else { continue };

        // Find the sector the ship is in
        let Some(&si) = coord_map.get(&(ship.x, ship.y)) else { continue };
        let sect = &sectors[si];
        if sect.off { continue; }

        // Must be a harbor owned by the same nation
        if sect.sector_type != SectorType::Harbor { continue; }
        if sect.own != ship.own { continue; }
        if sect.effic < 2 { continue; }

        let budget = &budgets[ship.own as usize];
        if budget.money < 0.0 { continue; }

        // Labor pool: crew contribution + harbor avail
        let crew_wf = etu * (ship.items.get(Item::Civil) as i32 / 2
                           + ship.items.get(Item::Milit) as i32 / 5);
        let avail_pool = crew_wf + sectors[si].avail as i32 * 100;
        if avail_pool <= 0 { continue; }

        let bwork = shpchr.bwork.max(1);

        // How much efficiency can we build this tick?
        let mut delta = avail_pool / bwork;
        let grow_cap = (etu as f32 * rates.ship_grow_scale) as i32;
        delta = delta.min(grow_cap).min((100 - ship.effic) as i32);
        if delta <= 0 { continue; }

        // Material check: consume LCM and HCM proportional to delta
        // LCM and HCM required for 100% are shpchr.lcm and shpchr.hcm
        let lcm_avail = sectors[si].items.get(Item::Lcm) as i32;
        let hcm_avail = sectors[si].items.get(Item::Hcm) as i32;

        // Reduce delta if not enough materials (mirrors get_materials())
        if shpchr.lcm > 0 {
            let lcm_pct = lcm_avail * 100 / shpchr.lcm;
            if lcm_pct < delta { delta = lcm_pct; }
        }
        if shpchr.hcm > 0 {
            let hcm_pct = hcm_avail * 100 / shpchr.hcm;
            if hcm_pct < delta { delta = hcm_pct; }
        }
        if delta <= 0 { continue; }

        // Consume materials
        let lcm_use = round_avg(shpchr.lcm as f64 * delta as f64 / 100.0) as i16;
        let hcm_use = round_avg(shpchr.hcm as f64 * delta as f64 / 100.0) as i16;
        sectors[si].items.add(Item::Lcm, -lcm_use);
        sectors[si].items.add(Item::Hcm, -hcm_use);

        // Deduct sector avail for labor beyond crew contribution
        let wf_used = delta * bwork;
        let harbor_labor = (wf_used - crew_wf).max(0);
        if harbor_labor > 0 {
            let avail_used = round_avg(harbor_labor as f64 / 100.0) as i16;
            let new_avail = (sectors[si].avail - avail_used).max(0);
            sectors[si].avail = new_avail;
        }

        // Build efficiency
        ship.effic += delta as i8;
        if ship.effic > 100 { ship.effic = 100; }

        // Cost
        let cost = shpchr.cost as f64 * delta as f64 / 100.0;
        budgets[ship.own as usize].money -= cost;
        budgets[ship.own as usize].bm[bm_idx::SHIP_BUILD].money -= cost;
        budgets[ship.own as usize].bm[bm_idx::SHIP_BUILD].count += 1;
    }
}

/// Build up plane efficiency in airfields.  Mirrors planerepair() in
/// src/lib/update/plane.c (the carrier-based repair path is not ported —
/// only airfield-based repair, which covers ordinary plane building).
pub(crate) fn prod_planes(
    planes:  &mut [empire_types::plane::Plane],
    sectors: &mut [empire_types::sector::Sector],
    budgets: &mut [Budget],
    etu:     i32,
    rates:   &UpdateRates,
) {
    let coord_map: HashMap<(Coord, Coord), usize> = sectors
        .iter().enumerate()
        .map(|(i, s)| ((s.x, s.y), i))
        .collect();

    for pln in planes.iter_mut() {
        if pln.own == 0 || pln.off || pln.effic >= 100 { continue; }

        let Some(pchr) = PlaneChr::for_type(pln.plane_type as usize) else { continue };

        let Some(&si) = coord_map.get(&(pln.x, pln.y)) else { continue };
        let sect = &sectors[si];

        if sect.off { continue; }
        if sect.sector_type != SectorType::Airfield { continue; }
        if sect.own != pln.own { continue; }

        let budget = &budgets[pln.own as usize];
        if budget.money < 0.0 { continue; }

        let avail_pool = sectors[si].avail as i32 * 100;
        if avail_pool <= 0 { continue; }

        let bwork = pchr.bwork.max(1);
        let mut delta = avail_pool / bwork;
        let grow_cap = (etu as f32 * rates.plane_grow_scale) as i32;
        delta = delta.min(grow_cap).min((100 - pln.effic) as i32);
        if delta <= 0 { continue; }

        let lcm_avail = sectors[si].items.get(Item::Lcm) as i32;
        let hcm_avail = sectors[si].items.get(Item::Hcm) as i32;
        if pchr.lcm > 0 {
            let lcm_pct = lcm_avail * 100 / pchr.lcm;
            if lcm_pct < delta { delta = lcm_pct; }
        }
        if pchr.hcm > 0 {
            let hcm_pct = hcm_avail * 100 / pchr.hcm;
            if hcm_pct < delta { delta = hcm_pct; }
        }
        if delta <= 0 { continue; }

        let lcm_use = round_avg(pchr.lcm as f64 * delta as f64 / 100.0) as i16;
        let hcm_use = round_avg(pchr.hcm as f64 * delta as f64 / 100.0) as i16;
        sectors[si].items.add(Item::Lcm, -lcm_use);
        sectors[si].items.add(Item::Hcm, -hcm_use);

        let wf_used = delta * bwork;
        let avail_used = round_avg(wf_used as f64 / 100.0) as i16;
        sectors[si].avail = (sectors[si].avail - avail_used).max(0);

        pln.effic += delta as i8;
        if pln.effic > 100 { pln.effic = 100; }

        let cost = pchr.cost as f64 * delta as f64 / 100.0;
        budgets[pln.own as usize].money -= cost;
        budgets[pln.own as usize].bm[bm_idx::PLANE_BUILD].money -= cost;
        budgets[pln.own as usize].bm[bm_idx::PLANE_BUILD].count += 1;
    }
}

/// Build up land unit efficiency.  Mirrors landrepair() in
/// src/lib/update/land.c.  Any owned sector works, but build rate is
/// only full speed at a headquarters or fortress -- everywhere else
/// it's cut to a third, matching 4.4.1.
pub(crate) fn prod_land(
    land_units: &mut [empire_types::land::LandUnit],
    sectors:    &mut [empire_types::sector::Sector],
    budgets:    &mut [Budget],
    etu: i32,
    rates: &UpdateRates,
) {
    let coord_map: HashMap<(Coord, Coord), usize> = sectors
        .iter().enumerate()
        .map(|(i, s)| ((s.x, s.y), i))
        .collect();

    for lnd in land_units.iter_mut() {
        if lnd.own == 0 || lnd.off || lnd.effic >= 100 { continue; }

        let Some(lchr) = LandChr::for_type(lnd.land_type as usize) else { continue };

        let Some(&si) = coord_map.get(&(lnd.x, lnd.y)) else { continue };
        let sect = &sectors[si];

        if sect.off { continue; }
        if sect.own != lnd.own { continue; }

        let budget = &budgets[lnd.own as usize];
        if budget.money < 0.0 { continue; }

        let avail_pool = sectors[si].avail as i32 * 100;
        if avail_pool <= 0 { continue; }

        let bwork = lchr.bwork.max(1);
        let mut delta = avail_pool / bwork;
        let grow_cap = (etu as f32 * rates.land_grow_scale) as i32;
        delta = delta.min(grow_cap).min((100 - lnd.effic) as i32);
        if delta <= 0 { continue; }

        let lcm_avail = sectors[si].items.get(Item::Lcm) as i32;
        let hcm_avail = sectors[si].items.get(Item::Hcm) as i32;
        if lchr.lcm > 0 {
            let lcm_pct = lcm_avail * 100 / lchr.lcm;
            if lcm_pct < delta { delta = lcm_pct; }
        }
        if lchr.hcm > 0 {
            let hcm_pct = hcm_avail * 100 / lchr.hcm;
            if hcm_pct < delta { delta = hcm_pct; }
        }
        if delta <= 0 { continue; }

        // Full speed only at headquarters/fortress; a third everywhere else.
        let full_speed = matches!(
            sect.sector_type,
            SectorType::Headquarters | SectorType::Fortress
        );
        let mut build = delta;
        if !full_speed { build /= 3; }
        if build <= 0 { continue; }

        let lcm_use = round_avg(lchr.lcm as f64 * build as f64 / 100.0) as i16;
        let hcm_use = round_avg(lchr.hcm as f64 * build as f64 / 100.0) as i16;
        sectors[si].items.add(Item::Lcm, -lcm_use);
        sectors[si].items.add(Item::Hcm, -hcm_use);

        let wf_used = delta * bwork;
        let avail_used = round_avg(wf_used as f64 / 100.0) as i16;
        sectors[si].avail = (sectors[si].avail - avail_used).max(0);

        lnd.effic += build as i8;
        if lnd.effic > 100 { lnd.effic = 100; }

        let cost = lchr.cost as f64 * build as f64 / 100.0;
        budgets[lnd.own as usize].money -= cost;
        budgets[lnd.own as usize].bm[bm_idx::UNIT_BUILD].money -= cost;
        budgets[lnd.own as usize].bm[bm_idx::UNIT_BUILD].count += 1;
    }
}

/// Ships with the OIL capability (oil exploration boat, oil derrick) drill
/// for oil, and ships with the FISH capability (fishing boat, trawler) catch
/// fish, while sitting in a sea sector.  Mirrors ship_produce() in
/// src/lib/update/ship.c.  Unlike land production, this isn't gated on ship
/// efficiency being under 100% — a fully-built ship is exactly when it
/// should be producing.
///
/// Cargo is capped by the ship type's real per-item capacity (ShipChr::
/// cargo_cap, ported from ship.config) — e.g. an oil exploration boat can
/// only hold 1 oil (it's a scout, not a hauler) while an oil derrick holds
/// 990. Once a ship is full, production for that item just stops; nothing
/// is lost.
pub(crate) fn ship_produce_ocean(
    ships:    &mut [empire_types::ship::Ship],
    sectors:  &mut [empire_types::sector::Sector],
    budgets:  &[Budget],
    nations:  &[empire_types::nation::Nation],
    etu: i32,
    world_x: i32,
    world_y: i32,
) {
    let mut nat_tech = [0.0f64; MAX_NATIONS + 1];
    for n in nations {
        nat_tech[n.cnum as usize] = n.tech;
    }

    let coord_map: HashMap<(Coord, Coord), usize> = sectors
        .iter().enumerate()
        .map(|(i, s)| ((s.x, s.y), i))
        .collect();

    let oil_dchr  = SectorChr::for_type(SectorType::OilField);
    let oil_prd   = ProductChr::get(oil_dchr.prd);
    let agri_dchr = SectorChr::for_type(SectorType::Agri);
    let agri_prd  = ProductChr::get(agri_dchr.prd);

    for ship in ships.iter_mut() {
        if ship.own == 0 || ship.off { continue; }
        let own = ship.own as usize;
        if budgets[own].money < 0.0 { continue; }

        let Some(shpchr) = ShipChr::for_type(ship.ship_type as usize) else { continue };
        if !shpchr.flags.intersects(ShipChrFlags::OIL | ShipChrFlags::FISH) { continue; }

        let Some(&si) = coord_map.get(&(ship.x, ship.y)) else { continue };
        if sectors[si].sector_type != SectorType::Sea { continue; }

        let tech = nat_tech.get(own).copied().unwrap_or(0.0);
        let work = total_work(
            100, etu,
            ship.items.get(Item::Civil),
            ship.items.get(Item::Milit),
            ship.items.get(Item::Uw),
            ITEM_MAX as i32,
        ) as f64;

        if shpchr.flags.contains(ShipChrFlags::PLATFORM) {
            if let Some(prd) = oil_prd {
                let p_e = prod_eff(prd, tech, oil_dchr.peff);
                let room = shpchr.cargo_cap(Item::Oil) - ship.items.get(Item::Oil);
                let field = platform_field(ship.x, ship.y, sectors, &coord_map, world_x, world_y);
                let gained = platform_drill(sectors, &field,
                    work * ship.effic as f64 / 100.0, p_e, room as i32);
                if gained > 0 {
                    ship.items.add(Item::Oil, gained as i16);
                }
            }
        } else if shpchr.flags.contains(ShipChrFlags::OIL) {
            if let Some(prd) = oil_prd {
                let p_e = prod_eff(prd, tech, oil_dchr.peff);
                if p_e > 0.0 {
                    let res_factor = sectors[si].oil as f64 / 100.0;
                    let mut gained = work * ship.effic as f64 / 100.0 * res_factor * p_e;
                    gained = gained.min(prod_resource_limit(&sectors[si], prd));
                    let mut gained = round_avg(gained) as i16;
                    let room = shpchr.cargo_cap(Item::Oil) - ship.items.get(Item::Oil);
                    if gained > room { gained = room.max(0); }
                    if gained > 0 {
                        ship.items.add(Item::Oil, gained);
                        deplete_resource(&mut sectors[si], prd, gained as f64);
                    }
                }
            }
        }

        if shpchr.flags.contains(ShipChrFlags::FISH) {
            if let Some(prd) = agri_prd {
                let p_e = prod_eff(prd, tech, agri_dchr.peff);
                if p_e > 0.0 {
                    let res_factor = sectors[si].fertil as f64 / 100.0;
                    // Fish don't deplete fertility (product nrdep=0 for food,
                    // same as land agri — matches 4.4.1: no resource check).
                    let gained = round_avg(work * ship.effic as f64 / 100.0 * res_factor * p_e) as i16;
                    let room = shpchr.cargo_cap(Item::Food) - ship.items.get(Item::Food);
                    let gained = gained.min(room.max(0));
                    if gained > 0 {
                        ship.items.add(Item::Food, gained);
                    }
                }
            }
        }
    }
}

/// The sectors an oil platform at (x, y) drills: every sector within
/// OIL_PLATFORM_RADIUS that still has oil, land included (it drills
/// sideways, under anyone's coast), richest first.  Returns indices
/// into `sectors`.
pub(crate) fn platform_field(
    x: Coord,
    y: Coord,
    sectors: &[empire_types::sector::Sector],
    coord_map: &HashMap<(Coord, Coord), usize>,
    world_x: i32,
    world_y: i32,
) -> Vec<usize> {
    use empire_types::ship_chr::OIL_PLATFORM_RADIUS;
    let mut field: Vec<usize> = crate::subs::geo::sectors_within(x, y, OIL_PLATFORM_RADIUS, world_x, world_y)
        .into_iter()
        .filter_map(|xy| coord_map.get(&xy).copied())
        .filter(|&si| sectors[si].oil > 0)
        .collect();
    // Richest first; ties in a fixed order so updates are reproducible.
    field.sort_by_key(|&si| (std::cmp::Reverse(sectors[si].oil), sectors[si].y, sectors[si].x));
    field
}

/// Oil left in a platform's field: content points times its yield.
pub(crate) fn platform_field_oil(sectors: &[empire_types::sector::Sector], field: &[usize]) -> i64 {
    use empire_types::ship_chr::OIL_PLATFORM_YIELD;
    field.iter().map(|&si| sectors[si].oil as i64 * OIL_PLATFORM_YIELD as i64).sum()
}

/// Drill an oil platform's field for one update.  `work` (already scaled
/// by the platform's efficiency) is spent on the richest sector first;
/// whatever that sector can't absorb moves on to the next.  Output per
/// unit of work follows the sector's oil content, as for a derrick, and
/// each OIL_PLATFORM_YIELD oil drilled takes one point of content.
/// Returns the oil drilled, at most `room`.
pub(crate) fn platform_drill(
    sectors: &mut [empire_types::sector::Sector],
    field: &[usize],
    work: f64,
    p_e: f64,
    room: i32,
) -> i32 {
    use empire_types::ship_chr::OIL_PLATFORM_YIELD;
    if p_e <= 0.0 || work <= 0.0 || room <= 0 {
        return 0;
    }
    let mut work_left = work;
    let mut room = room;
    let mut total = 0;
    for &si in field {
        if room <= 0 || work_left <= 0.0 {
            break;
        }
        let oil = sectors[si].oil as i32;
        if oil <= 0 {
            continue;
        }
        let per_work = oil as f64 / 100.0 * p_e;
        let wanted = work_left * per_work;
        let gained = wanted.min((oil * OIL_PLATFORM_YIELD) as f64).min(room as f64);
        let gained = (gained.floor() as i32).max(0);
        if gained == 0 {
            break;
        }
        work_left -= gained as f64 / per_work;
        let depletion = (round_avg(gained as f64 / OIL_PLATFORM_YIELD as f64)).clamp(0, oil);
        sectors[si].oil = (oil - depletion) as u8;
        room -= gained;
        total += gained;
    }
    total
}

// ── Mobility (mobility.c) ─────────────────────────────────────────────────────

fn mob_inc_all(
    sectors:    &mut [empire_types::sector::Sector],
    ships:      &mut [empire_types::ship::Ship],
    planes:     &mut [empire_types::plane::Plane],
    land_units: &mut [empire_types::land::LandUnit],
    etu: i32,
    rates: &UpdateRates,
) {
    for s in sectors.iter_mut()    { mob_inc_sect(s, etu, rates); }
    for s in ships.iter_mut()      { mob_inc_ship(s, etu, rates); }
    for p in planes.iter_mut()     { mob_inc_plane(p, etu, rates); }
    for l in land_units.iter_mut() { mob_inc_land(l,  etu, rates); }
}

fn mob_inc_sect(s: &mut empire_types::sector::Sector, etu: i32, rates: &UpdateRates) {
    if s.own == 0 { return; }
    let dchr = SectorChr::for_type(s.sector_type);
    if dchr.is_water || dchr.is_sanct { return; }

    let value = s.mobil as i32 + (etu as f32 * rates.sect_mob_scale) as i32;
    s.mobil = value.min(rates.sect_mob_max).min(127) as i8;
}

fn mob_inc_ship(s: &mut empire_types::ship::Ship, etu: i32, rates: &UpdateRates) {
    if s.own == 0 { return; }
    let value = s.mobil as i32 + (etu as f32 * rates.ship_mob_scale) as i32;
    s.mobil = value.min(rates.ship_mob_max).min(127) as i8;
}

fn mob_inc_plane(p: &mut empire_types::plane::Plane, etu: i32, rates: &UpdateRates) {
    if p.own == 0 { return; }
    let value = p.mobil as i32 + (etu as f32 * rates.plane_mob_scale) as i32;
    p.mobil = value.min(rates.plane_mob_max).min(127) as i8;
}

fn mob_inc_land(l: &mut empire_types::land::LandUnit, etu: i32, rates: &UpdateRates) {
    if l.own == 0 { return; }
    let value = l.mobil as i32 + (etu as f32 * rates.land_mob_scale) as i32;
    l.mobil = value.min(rates.land_mob_max).min(127) as i8;
}

// ── Populace (populace.c) ─────────────────────────────────────────────────────

/// Remove unowned sectors with no population.
/// Mirrors check_pop_loss() in src/lib/update/populace.c
fn check_pop_loss(s: &mut empire_types::sector::Sector) {
    let civ = s.items.get(Item::Civil);
    let mil = s.items.get(Item::Milit);
    if civ == 0 {
        s.work = 100;
        s.loyal = 0;
        s.old_own = s.own;
    }
    if s.own != 0 && civ == 0 && mil == 0 {
        s.own = 0;
        s.old_own = 0;
        s.mobil = 0;
        // Hired workers don't stay to work an abandoned sector.
        s.items.set(Item::Uw, 0);
    }
}

/// Compute available worker-ETUs for a sector.
/// Mirrors total_work() in src/lib/update/populace.c
fn total_work(sctwork: u8, etu: i32, civil: i16, milit: i16, uw: i16, maxpop: i32) -> i32 {
    let c = (civil as i32).min(maxpop) as f64;
    let m = (milit as i32).min(maxpop) as f64;
    let u = (uw as i32).min(maxpop) as f64;
    round_avg((c * sctwork as f64 / 100.0 + m / 2.5 + u) * etu as f64 / 100.0)
}

// ── Prepare sects (prepare.c) ─────────────────────────────────────────────────

pub(crate) fn prepare_sects(
    sectors: &mut [empire_types::sector::Sector],
    budgets: &mut [Budget],
    nations: &[empire_types::nation::Nation],
    etu: i32,
    rates: &UpdateRates,
    verbose: bool,
) {
    for s in sectors.iter_mut() {
        let dchr = SectorChr::for_type(s.sector_type);
        if dchr.is_water || dchr.is_sanct { continue; }

        let own = s.own as usize;

        // Compute available workforce for this sector
        let maxpop = dchr.maxpop.max(1);
        let civ  = s.items.get(Item::Civil);
        let mil  = s.items.get(Item::Milit);
        let uw   = s.items.get(Item::Uw);
        let work = total_work(s.work, etu, civ, mil, uw, maxpop);
        // Clamp avail: existing rollover (capped) + new work
        s.avail = (s.avail / 2 + work as i16).min(10000);

        if own == 0 { continue; }

        // Tax civilians
        let civ_tax = if s.old_own == s.own {
            civ as f64 * etu as f64 * rates.money_civ * s.effic as f64 / 100.0
        } else {
            civ as f64 * etu as f64 * rates.money_civ * s.effic as f64 / 100.0 / 4.0
        };
        if s.old_own == s.own {
            budgets[own].oldowned_civs += civ as i64;
        }
        budgets[own].civ.count += civ as i64;
        budgets[own].civ.money += civ_tax;
        budgets[own].money     += civ_tax;

        // Pay utility workers (negative: they are hired, not taxed).
        // Empire 5; 4.4.1 taxed its uw.  See commands/labor.rs.
        let uw_pay = uw as f64 * etu as f64 * rates.money_uw;
        budgets[own].uw.count += uw as i64;
        budgets[own].uw.money += uw_pay;
        budgets[own].money    += uw_pay;

        // Pay military (negative — costs money)
        let mil_pay = mil as f64 * etu as f64 * rates.money_mil;
        budgets[own].mil.count += mil as i64;
        budgets[own].mil.money += mil_pay;
        budgets[own].money     += mil_pay;

        // Bank income
        if s.sector_type == SectorType::Bank {
            let bars   = s.items.get(Item::Bar);
            let income = bars as f64 * etu as f64 * rates.bankint * s.effic as f64 / 100.0;
            budgets[own].bars.count += bars as i64;
            budgets[own].bars.money += income;
            budgets[own].money      += income;
        }

        // Feed population — starvation, growth, and work improvement
        do_feed(s, etu, rates, verbose);

        // Cap civilians and uw at sector maxpop (mirrors trunc_people in 4.4.1 human.c).
        // Without this, 30% birth rate per update (etu=60) fills every sector to i16::MAX.
        let maxpop16 = maxpop as i16;
        if s.items.get(Item::Civil) > maxpop16 { s.items.set(Item::Civil, maxpop16); }
        if s.items.get(Item::Uw)    > maxpop16 { s.items.set(Item::Uw,    maxpop16); }

        check_pop_loss(s);

        // 4.4.1 populace(): sectors with zero loyalty that haven't been claimed
        // by the current owner yet get their old_own normalized immediately.
        // This happens for all freshly created sectors (fairland, explore, capital).
        if s.loyal == 0 && s.old_own != s.own && s.own != 0 {
            s.old_own = s.own;
        }
    }
    let _ = nations;
}

/// Pay the utility workers aboard ships and land units; those in sectors
/// are paid in prepare_sects.  Workers cost the same wherever they are,
/// so parking them on a ship doesn't save their wages.
pub(crate) fn pay_unit_workers(
    ships: &[empire_types::ship::Ship],
    land_units: &[empire_types::land::LandUnit],
    budgets: &mut [Budget],
    etu: i32,
    rates: &UpdateRates,
) {
    let carried = ships.iter().map(|s| (s.own, s.items.get(Item::Uw)))
        .chain(land_units.iter().map(|l| (l.own, l.items.get(Item::Uw))));
    for (own, uw) in carried {
        if own == 0 || uw <= 0 { continue; }
        let pay = uw as f64 * etu as f64 * rates.money_uw;
        let b = &mut budgets[own as usize];
        b.uw.count += uw as i64;
        b.uw.money += pay;
        b.money    += pay;
    }
}

/// Food the people in `items` eat in `etu` ETUs.
/// ref: food_needed() in src/lib/update/human.c
pub(crate) fn food_needed(items: &empire_types::commodity::Inventory, etu: i32, rates: &UpdateRates) -> f64 {
    let people = items.get(Item::Civil) as f64 + items.get(Item::Milit) as f64
        + items.get(Item::Uw) as f64;
    etu as f64 * rates.eatrate * people
}

/// How many of the people in `items` the food can't feed for `etu` ETUs:
/// none, all those it can't, but never more than half.
/// ref: famine_victims() in src/lib/update/human.c
pub(crate) fn famine_victims(items: &empire_types::commodity::Inventory, etu: i32, rates: &UpdateRates) -> i32 {
    let can_eat = items.get(Item::Food) as f64 / (etu as f64 * rates.eatrate);
    let people = items.get(Item::Civil) as i32 + items.get(Item::Milit) as i32
        + items.get(Item::Uw) as i32;
    if people as f64 <= can_eat { return 0; }
    if can_eat <= (people / 2) as f64 { return people / 2; }
    (people as f64 - can_eat) as i32
}

/// Feed the people on a ship or in a land unit; returns how many starved.
/// Utility workers go hungry first, then civilians, then military.
/// ref: feed_people() in src/lib/update/human.c
fn feed_people(items: &mut empire_types::commodity::Inventory, etu: i32, rates: &UpdateRates) -> i32 {
    let mut to_starve = famine_victims(items, etu, rates);
    let mut starved = 0;
    for who in [Item::Uw, Item::Civil, Item::Milit] {
        let n = to_starve.min(items.get(who) as i32);
        items.add(who, -(n as i16));
        starved += n;
        to_starve -= n;
    }
    let eaten = round_avg(food_needed(items, etu, rates)) as i16;
    items.set(Item::Food, (items.get(Item::Food) - eaten).max(0));
    starved
}

/// Feed every ship's and land unit's people.  A ship short of food first
/// takes what the land units it carries can spare.  Returns, per nation,
/// a line for each ship or unit where people starved.
/// ref: feed_ship() in src/lib/update/ship.c, prep_lands() in land.c
pub(crate) fn feed_units(
    ships: &mut [empire_types::ship::Ship],
    land_units: &mut [empire_types::land::LandUnit],
    etu: i32,
    rates: &UpdateRates,
) -> BTreeMap<NatId, Vec<String>> {
    let mut report: BTreeMap<NatId, Vec<String>> = BTreeMap::new();
    for sp in ships.iter_mut() {
        if sp.own == 0 { continue; }
        let needed = food_needed(&sp.items, etu, rates).ceil() as i32;
        for lp in land_units.iter_mut() {
            if needed <= sp.items.get(Item::Food) as i32 { break; }
            if lp.own == 0 || lp.ship != sp.uid { continue; }
            let give = lp.items.get(Item::Food) as f64 - food_needed(&lp.items, etu, rates);
            if give < 1.0 { continue; }
            let take = (give as i32).min(needed - sp.items.get(Item::Food) as i32) as i16;
            sp.items.add(Item::Food, take);
            lp.items.add(Item::Food, -take);
        }
        let n = feed_people(&mut sp.items, etu, rates);
        if n > 0 {
            let name = ShipChr::for_type(sp.ship_type as usize).map_or("ship", |c| c.name);
            report.entry(sp.own).or_default().push(format!("{n} starved on {name} #{}", sp.uid));
        }
    }
    for lp in land_units.iter_mut() {
        if lp.own == 0 { continue; }
        let n = feed_people(&mut lp.items, etu, rates);
        if n > 0 {
            let name = empire_types::land_chr::LandChr::for_type(lp.land_type as usize)
                .map_or("land unit", |c| c.name);
            report.entry(lp.own).or_default().push(format!("{n} starved in {name} #{}", lp.uid));
        }
    }
    report
}

/// Utility workers quit a nation that ends the update broke: they leave
/// every sector, ship and land unit.  Returns (nation, workers lost).
pub(crate) fn unpaid_workers_quit(
    nations: &[empire_types::nation::Nation],
    sectors: &mut [empire_types::sector::Sector],
    ships: &mut [empire_types::ship::Ship],
    land_units: &mut [empire_types::land::LandUnit],
) -> Vec<(NatId, i64)> {
    let mut broke = [false; MAX_NATIONS + 1];
    for n in nations {
        if n.money < 0 && (n.cnum as usize) <= MAX_NATIONS {
            broke[n.cnum as usize] = true;
        }
    }
    let mut lost = [0i64; MAX_NATIONS + 1];
    let mut quit = |own: NatId, items: &mut empire_types::commodity::Inventory| {
        let uw = items.get(Item::Uw);
        if uw > 0 && broke[own as usize] {
            lost[own as usize] += uw as i64;
            items.set(Item::Uw, 0);
        }
    };
    for s in sectors.iter_mut()    { quit(s.own, &mut s.items); }
    for s in ships.iter_mut()      { quit(s.own, &mut s.items); }
    for l in land_units.iter_mut() { quit(l.own, &mut l.items); }
    lost.iter().enumerate()
        .filter(|(_, &n)| n > 0)
        .map(|(c, &n)| (c as NatId, n))
        .collect()
}

pub(crate) fn pay_reserve(
    nat: &empire_types::nation::Nation,
    budget: &mut Budget,
    etu: i32,
    rates: &UpdateRates,
) {
    let pay = nat.reserve as f64 * rates.money_res * etu as f64;
    budget.mil.money += pay;
    budget.money     += pay;
}

// ── Sector production (produce.c + sect.c) ───────────────────────────────────

pub(crate) fn produce_sects(
    sectors: &mut [empire_types::sector::Sector],
    budgets: &mut [Budget],
    nations:  &[empire_types::nation::Nation],
    etu: i32,
    rates: &UpdateRates,
    verbose: bool,
) {
    let _ = verbose;
    // Build a nation-level lookup (cnum → tech level for produce())
    let mut nat_tech  = [0.0f64; MAX_NATIONS + 1];
    let mut nat_edu   = [0.0f64; MAX_NATIONS + 1];
    for n in nations {
        nat_tech[n.cnum as usize]  = n.tech;
        nat_edu[n.cnum as usize]   = n.education;
    }

    for s in sectors.iter_mut() {
        let own = s.own as usize;
        if own == 0 { continue; }
        let dchr = SectorChr::for_type(s.sector_type);
        if dchr.is_water || dchr.is_sanct { continue; }

        // Sector maintenance cost
        if dchr.maint > 0 {
            let cost = etu as f64 * dchr.maint as f64;
            budgets[own].money -= cost;
            budgets[own].bm[bm_idx::SECTOR_MAINT].money -= cost;
        }

        if s.off || budgets[own].money < 0.0 {
            s.avail = 0;
            continue;
        }

        // Efficiency build towards 100% (or towards new_type if redesignated)
        if s.effic < 100 || s.sector_type != s.new_type {
            let build_cost = build_eff(s, dchr);
            budgets[own].money -= build_cost;
            budgets[own].bm[bm_idx::SECTOR_BUILD].money -= build_cost;
        }

        // Enlistment: convert civs → mil
        if dchr.is_enlist && s.effic >= 60 && s.old_own == s.own {
            enlist(s, own, budgets, etu);
        }

        // Production (sector must be >= 60% efficient)
        if s.effic >= 60 && dchr.prd != PRD_NONE {
            if let Some(prd) = ProductChr::get(dchr.prd) {
                let level = match prd.nlndx {
                    Some(NatLevel::Tech)      => nat_tech[own],
                    Some(NatLevel::Education) => nat_edu[own],
                    _                          => 0.0,
                };
                produce(s, own, prd, level, dchr.peff, budgets);
            }
        }
    }
}

/// Build up sector efficiency by 1 unit; return cash cost.
/// Mirrors buildeff() in src/lib/update/sect.c
pub(crate) fn build_eff(
    s: &mut empire_types::sector::Sector,
    dchr: &SectorChr,
) -> f64 {
    let avail = s.avail as i32 / 2 * 100;
    let mut cost = 0.0f64;

    if s.sector_type != s.new_type {
        // Tear down: easier than building
        let bwork = if dchr.bwork > 0 { dchr.bwork } else { 1 };
        let build = (4 * avail / bwork).min(s.effic as i32);
        s.effic -= build as i8;
        if s.effic <= 0 {
            s.effic = 0;
            s.sector_type = s.new_type;
        }
        cost += build as f64 / 4.0;
    }

    if s.sector_type == s.new_type {
        let new_dchr = SectorChr::for_type(s.sector_type);
        let bwork = if new_dchr.bwork > 0 { new_dchr.bwork } else { 1 };
        let delta = (avail / bwork).min(100 - s.effic as i32);
        if delta > 0 {
            s.effic += delta as i8;
            cost += delta as f64 * new_dchr.cost as f64 / 100.0;
        }
    }

    let new_avail = (s.avail + 1) / 2 + (avail / 100) as i16;
    s.avail = new_avail;
    cost
}

fn enlist(
    s: &mut empire_types::sector::Sector,
    own: usize,
    budgets: &mut [Budget],
    etu: i32,
) {
    let civ = s.items.get(Item::Civil);
    let mil = s.items.get(Item::Milit);
    let max_mil = civ / 2 - mil;
    if max_mil <= 0 { return; }

    let enlisted = ((etu as f64 * (10.0 + mil as f64) * 0.05) as i16).min(max_mil);
    if enlisted <= 0 { return; }

    s.items.add(Item::Civil, -enlisted);
    s.items.add(Item::Milit,  enlisted);
    budgets[own].money -= enlisted as f64 * 3.0;
}

/// Run production for one sector.
/// Mirrors produce() in src/lib/update/produce.c
fn produce(
    s: &mut empire_types::sector::Sector,
    own: usize,
    prd: &ProductChr,
    level: f64,
    peff: i32,
    budgets: &mut [Budget],
) {
    let p_e = prod_eff(prd, level, peff);
    if p_e <= 0.0 { return; }

    let output = prod_output(s, prd, p_e);
    if output <= 0.0 { return; }

    let cost = prd.cost as f64 * output / p_e;
    budgets[own].money -= cost;
    budgets[own].prod[s.sector_type as usize].count += output as i64;
    budgets[own].prod[s.sector_type as usize].money -= cost;

    if let Some(nat_lev) = prd.level {
        budgets[own].level[nat_lev as usize] += output;
    }
}

/// Return production efficiency for `prd` at `level`.
/// Zero means level is too low.  Mirrors prod_eff() in produce.c
/// `peff` is dchr.peff (sector production efficiency percent, e.g. 900 for agri).
pub(crate) fn prod_eff(prd: &ProductChr, level: f64, peff: i32) -> f64 {
    let level_pe = match prd.nlndx {
        None => 1.0,
        Some(_) => {
            let delta = level - prd.nlmin as f64;
            if delta < 0.0 { return 0.0; }
            let lag = (prd.nllag as f64 + delta).max(1.0);
            delta / lag
        }
    };
    level_pe * peff as f64 / 100.0
}

/// Compute how much a sector produces in one tick.
/// Mirrors prod_output() in produce.c (simplified: no resource depletion yet)
fn prod_output(
    s: &mut empire_types::sector::Sector,
    prd: &ProductChr,
    p_e: f64,
) -> f64 {
    if s.avail <= 0 { return 0.0; }

    // Material limit: how many units we can make from available inputs
    let material_limit = prod_materials_limit(s, prd);
    let unit_work = prd.bwork.max(1) as f64;
    // Resource quality reduces worker effectiveness (4.4.1: p_e = effic/100 * resource/100).
    // This applies even when nrdep=0 (iron, food) — resource quality still limits productivity.
    let res_factor = resource_val(s, &prd.resource) as f64 / 100.0;
    let worker_limit = s.avail as f64 * (s.effic as f64 / 100.0) * res_factor / unit_work;
    // Resource limit (depletion cap — only matters when nrdep > 0)
    let res_limit = prod_resource_limit(s, prd);

    let material_consume = material_limit.min(worker_limit).min(res_limit);
    if material_consume <= 0.0 { return 0.0; }

    let mut output = material_consume * p_e;

    // If producing an item, floor and clamp to ITEM_MAX - current
    if let Some(item) = prd.item {
        output = output.floor();
        let current = s.items.get(item) as f64;
        let item_max = s.item_max() as f64;
        if current + output > item_max {
            output = (item_max - current).max(0.0);
        }
        if output > 0.0 {
            s.items.add(item, output as i16);
            // Consume materials
            consume_materials(s, prd, output / p_e);
        }
    } else {
        // Level production: consume materials
        consume_materials(s, prd, material_consume);
    }

    // Deplete natural resource if applicable
    deplete_resource(s, prd, material_consume);

    // Deduct worker-ETUs used (4.4.1: work_used = bwork * consume / p_e)
    let p_e = (s.effic as f64 / 100.0 * res_factor).max(0.001);
    let work_used = round_avg(unit_work * material_consume / p_e) as i16;
    s.avail = (s.avail - work_used).max(0);

    output
}

pub(crate) fn prod_materials_limit(s: &empire_types::sector::Sector, prd: &ProductChr) -> f64 {
    let mut count = 9999.0f64;
    for input in prd.inputs.iter().flatten() {
        let available = s.items.get(input.item) as f64;
        let n = available / input.amount as f64;
        if n < count { count = n; }
    }
    count
}

pub(crate) fn prod_resource_limit(s: &empire_types::sector::Sector, prd: &ProductChr) -> f64 {
    if prd.nrdep == 0 { return 9999.0; }
    let res_val = resource_val(s, &prd.resource);
    res_val as f64 * 100.0 / prd.nrdep as f64
}

pub(crate) fn resource_val(s: &empire_types::sector::Sector, resource: &Resource) -> u8 {
    match resource {
        Resource::None   => 100,
        Resource::Min    => s.min,
        Resource::Gold   => s.gmin,
        Resource::Fert   => s.fertil,
        Resource::OilRes => s.oil,
        Resource::Uran   => s.uran,
    }
}

fn consume_materials(
    s: &mut empire_types::sector::Sector,
    prd: &ProductChr,
    count: f64,
) {
    for input in prd.inputs.iter().flatten() {
        let consumed = (input.amount as f64 * count).round() as i16;
        s.items.add(input.item, -consumed);
    }
}

fn deplete_resource(
    s: &mut empire_types::sector::Sector,
    prd: &ProductChr,
    count: f64,
) {
    if prd.nrdep == 0 { return; }
    let depletion = round_avg(prd.nrdep as f64 * count / 100.0) as i32;
    match prd.resource {
        Resource::None   => {}
        Resource::Min    => s.min    = (s.min    as i32 - depletion).max(0) as u8,
        Resource::Gold   => s.gmin   = (s.gmin   as i32 - depletion).max(0) as u8,
        Resource::Fert   => s.fertil = (s.fertil as i32 - depletion).max(0) as u8,
        Resource::OilRes => s.oil    = (s.oil    as i32 - depletion).max(0) as u8,
        Resource::Uran   => s.uran   = (s.uran   as i32 - depletion).max(0) as u8,
    }
}

// ── Feed population (populace.c — do_feed) ───────────────────────────────────
//
// Called per owned sector during prepare_sects.
// Mirrors do_feed() in src/lib/update/populace.c.

pub(crate) fn do_feed(
    s: &mut empire_types::sector::Sector,
    etu: i32,
    rates: &UpdateRates,
    verbose: bool,
) {
    let civ  = s.items.get(Item::Civil)  as f64;
    let mil  = s.items.get(Item::Milit)  as f64;
    let uw   = s.items.get(Item::Uw)     as f64;
    let food = s.items.get(Item::Food)   as f64;

    if (civ + mil + uw) == 0.0 { return; }

    // Births — computed before eating so babies also eat this ETU.
    // Utility workers are hired, not born (Empire 5).
    let new_civ = (civ * etu as f64 * rates.obrate).floor();
    let new_uw  = 0.0;

    // Food needed: everyone eats + food to grow babies to maturity
    let eat_need  = (civ + new_civ + mil + uw + new_uw) * rates.eatrate * etu as f64;
    let grow_need = (new_civ + new_uw) * rates.babyeat;
    let total_need = eat_need + grow_need;

    if total_need <= 0.0 { return; }

    if food >= total_need {
        s.items.set(Item::Food, (food - total_need).floor() as i16);
        // Babies arrive
        let nc = round_avg(new_civ) as i16;
        let nu = round_avg(new_uw)  as i16;
        s.items.add(Item::Civil, nc);
        s.items.add(Item::Uw,    nu);
        // Workers improve with a full belly (cap 100)
        let bump = (etu as f64 * 0.5).round() as i32;
        s.work = (s.work as i32 + bump).min(100) as u8;
        if verbose && (nc > 0 || nu > 0) {
            debug!(x = s.x, y = s.y, ate = total_need as i32, civ = nc, uw = nu, "feed: growth");
        }
    } else {
        // Starvation — kill up to half of civs and uw proportionally
        let frac = if food > 0.0 { 1.0 - food / total_need } else { 1.0 };
        let dead_civ = round_avg(civ * frac * 0.5) as i16;
        let dead_uw  = round_avg(uw  * frac * 0.5) as i16;
        s.items.add(Item::Civil, -dead_civ);
        s.items.add(Item::Uw,   -dead_uw);
        s.items.set(Item::Food, 0);
        if verbose || dead_civ > 0 || dead_uw > 0 {
            debug!(x = s.x, y = s.y, dead_civ, dead_uw, "feed: STARVATION");
        }
    }
}

// ── Delivery (finish.c — dodeliver) ──────────────────────────────────────────
//
// Deliver items above threshold to a direct hex neighbor.
// Handles del[item].path values 1-6.  Path 7 is handled by do_distribute.
// Mobility cost = (amount * weight) / packing / DELIVER_BONUS.

fn do_deliver(
    sectors: &mut Vec<empire_types::sector::Sector>,
    coord_map: &HashMap<(Coord, Coord), usize>,
    world_x: i32,
    world_y: i32,
    verbose: bool,
) {
    for i in 0..sectors.len() {
        if sectors[i].own == 0 { continue; }
        let dchr = SectorChr::for_type(sectors[i].sector_type);
        if dchr.is_water || dchr.is_sanct { continue; }

        let (x, y, own, st, effic) = (
            sectors[i].x, sectors[i].y, sectors[i].own,
            sectors[i].sector_type, sectors[i].effic,
        );

        for &item in &ALL_ITEMS {
            let dir = sectors[i].del[item as usize].path & 7;
            if dir == 0 || dir == 7 { continue; }

            let threshold = sectors[i].del[item as usize].threshold;
            let have = sectors[i].items.get(item);
            if have <= threshold { continue; }

            let surplus = (have - threshold) as f64;
            let ichr = ItemChr::for_item(item);
            let pack = dchr.pack_mult(&ichr.packing, effic) as f64;

            // How much can we move with current mobility?
            let mob_avail = sectors[i].mobil.max(0) as f64;
            let full_cost = surplus * ichr.weight as f64 / pack / DELIVER_BONUS;
            let (amount, mob_cost) = if full_cost <= mob_avail {
                (surplus, full_cost)
            } else {
                let a = (mob_avail * pack * DELIVER_BONUS / ichr.weight as f64).floor();
                (a, mob_avail)
            };
            let amount = amount as i16;
            if amount <= 0 { continue; }

            // Find destination neighbor
            let (nx, ny) = neighbor_xy(x, y, dir, world_x, world_y);
            let Some(&j) = coord_map.get(&(nx, ny)) else { continue };
            if sectors[j].own != own { continue; }

            let room = sectors[j].item_room(item);
            let actual = amount.min(room.max(0));
            if actual <= 0 { continue; }

            sectors[i].items.add(item, -actual);
            sectors[i].mobil -= mob_cost as i8;
            sectors[j].items.add(item, actual);

            if verbose {
                debug!(
                    from_x = x, from_y = y, to_x = nx, to_y = ny,
                    item = %item.mnemonic(), amount = actual,
                    "deliver"
                );
            }
        }
    }
}

// ── Distribution (finish.c — dodistribute / assemble_dist_paths) ─────────────
//
// Two-pass export/import:
//   EXPORT: sectors with surplus move items toward their dist center.
//   IMPORT: sectors with deficit pull items from their dist center.
// Path cost computed by Dijkstra from each unique dist center.

/// Dijkstra from `(cx, cy)` through sectors owned by `own`.
/// Returns a map (x, y) → minimum mob cost to reach that sector from center.
fn dijkstra_dist(
    center_x: Coord,
    center_y: Coord,
    own: u8,
    sectors: &[empire_types::sector::Sector],
    coord_map: &HashMap<(Coord, Coord), usize>,
    world_x: i32,
    world_y: i32,
) -> HashMap<(Coord, Coord), f64> {
    // Priority queue: (Reverse(cost), x, y)
    let mut heap: BinaryHeap<(Reverse<u64>, Coord, Coord)> = BinaryHeap::new();
    let mut dist: HashMap<(Coord, Coord), f64> = HashMap::new();

    let cost_to_u64 = |c: f64| (c * 1_000_000.0) as u64;

    let start = coord_map.get(&(center_x, center_y)).copied();
    if let Some(start_idx) = start {
        if sectors[start_idx].own == own {
            dist.insert((center_x, center_y), 0.0);
            heap.push((Reverse(0), center_x, center_y));
        }
    }

    while let Some((Reverse(_), x, y)) = heap.pop() {
        let cur_cost = match dist.get(&(x, y)) { Some(&c) => c, None => continue };

        for dir in 1u8..=6 {
            let (nx, ny) = neighbor_xy(x, y, dir, world_x, world_y);
            let Some(&ni) = coord_map.get(&(nx, ny)) else { continue };
            let ns = &sectors[ni];
            if ns.own != own { continue; }

            // Cost to enter, including any road discount: roads are what let a
            // nation push commodities further from its distribution centre.
            // ref: dist.c/supply.c path_find(..., MOB_MOVE)
            let edge = ns.mcost(MobType::Move);
            if edge < 0.0 { continue; } // impassable

            let new_cost = cur_cost + edge;
            if new_cost < *dist.get(&(nx, ny)).unwrap_or(&f64::MAX) {
                dist.insert((nx, ny), new_cost);
                heap.push((Reverse(cost_to_u64(new_cost)), nx, ny));
            }
        }
    }

    dist
}

fn do_distribute(
    sectors: &mut Vec<empire_types::sector::Sector>,
    coord_map: &HashMap<(Coord, Coord), usize>,
    world_x: i32,
    world_y: i32,
    verbose: bool,
) {
    // Collect the set of unique (own, dist_x, dist_y) groups
    let mut groups: HashMap<(u8, Coord, Coord), Vec<usize>> = HashMap::new();
    for (i, s) in sectors.iter().enumerate() {
        if s.own == 0 { continue; }
        let dchr = SectorChr::for_type(s.sector_type);
        if dchr.is_water || dchr.is_sanct { continue; }
        // Include sectors with any non-zero distribution threshold
        let has_dist = ALL_ITEMS.iter().any(|&it| s.del[it as usize].threshold != 0);
        if !has_dist { continue; }
        groups.entry((s.own, s.dist_x, s.dist_y)).or_default().push(i);
    }

    // For each group, compute Dijkstra costs then run export+import
    for ((own, cx, cy), member_idxs) in &groups {
        let path_cost = dijkstra_dist(*cx, *cy, *own, sectors, coord_map, world_x, world_y);

        // Find the dist center sector index
        let Some(&center_idx) = coord_map.get(&(*cx, *cy)) else { continue };
        if sectors[center_idx].own != *own { continue; }

        // ── EXPORT pass ──────────────────────────────────────────────────────
        for &si in member_idxs {
            if si == center_idx { continue; } // center doesn't export to itself
            let cost = match path_cost.get(&(sectors[si].x, sectors[si].y)) {
                Some(&c) if c > 0.0 => c,
                _ => continue,
            };
            let (sx, sy, st, effic) = (
                sectors[si].x, sectors[si].y,
                sectors[si].sector_type, sectors[si].effic,
            );
            for &item in &ALL_ITEMS {
                let threshold = sectors[si].del[item as usize].threshold;
                if threshold == 0 { continue; }
                let have = sectors[si].items.get(item);
                if have <= threshold { continue; }

                let surplus = (have - threshold) as f64;
                let ichr = ItemChr::for_item(item);
                let dchr = SectorChr::for_type(st);
                let pack = dchr.pack_mult(&ichr.packing, effic) as f64;

                let mob_avail = sectors[si].mobil.max(0) as f64;
                let full_mob  = surplus * ichr.weight as f64 * cost / pack / DIST_BONUS;
                let (amount, mob_cost) = if full_mob <= mob_avail {
                    (surplus, full_mob)
                } else {
                    let a = (mob_avail * pack * DIST_BONUS / (ichr.weight as f64 * cost)).floor();
                    (a, mob_avail)
                };
                let amount = amount as i16;
                if amount <= 0 { continue; }

                let center_room = sectors[center_idx].item_room(item);
                let actual = amount.min(center_room.max(0));
                if actual <= 0 { continue; }

                sectors[si].items.add(item, -actual);
                sectors[si].mobil -= mob_cost as i8;
                sectors[center_idx].items.add(item, actual);

                if verbose {
                    debug!(
                        x = sx, y = sy, cx = *cx, cy = *cy,
                        item = %item.mnemonic(), amount = actual,
                        "dist EXPORT"
                    );
                }
            }
        }

        // ── IMPORT pass ──────────────────────────────────────────────────────
        for &si in member_idxs {
            if si == center_idx { continue; }
            let cost = match path_cost.get(&(sectors[si].x, sectors[si].y)) {
                Some(&c) if c > 0.0 => c,
                _ => continue,
            };
            let (sx, sy, st, effic) = (
                sectors[si].x, sectors[si].y,
                sectors[si].sector_type, sectors[si].effic,
            );
            for &item in &ALL_ITEMS {
                let threshold = sectors[si].del[item as usize].threshold;
                if threshold == 0 { continue; }
                let have = sectors[si].items.get(item);
                if have >= threshold { continue; }

                let deficit = (threshold - have) as f64;
                let available = sectors[center_idx].items.get(item);
                if available <= 0 { continue; }

                let want = deficit.min(available as f64);
                let ichr = ItemChr::for_item(item);
                let dchr = SectorChr::for_type(st);
                let pack = dchr.pack_mult(&ichr.packing, effic) as f64;

                let mob_avail = sectors[si].mobil.max(0) as f64;
                let full_mob  = want * ichr.weight as f64 * cost / pack / DIST_BONUS;
                let (amount, mob_cost) = if full_mob <= mob_avail {
                    (want, full_mob)
                } else {
                    let a = (mob_avail * pack * DIST_BONUS / (ichr.weight as f64 * cost)).floor();
                    (a, mob_avail)
                };
                let amount = amount as i16;
                if amount <= 0 { continue; }

                let dest_room = sectors[si].item_room(item);
                let actual = amount.min(dest_room.max(0));
                if actual <= 0 { continue; }

                sectors[center_idx].items.add(item, -actual);
                sectors[si].items.add(item, actual);
                sectors[si].mobil -= mob_cost as i8;

                if verbose {
                    debug!(
                        cx = *cx, cy = *cy, x = sx, y = sy,
                        item = %item.mnemonic(), amount = actual,
                        "dist IMPORT"
                    );
                }
            }
        }
    }
}

// ── Finish sects (finish.c) ───────────────────────────────────────────────────

pub(crate) fn finish_sects(
    sectors: &mut [empire_types::sector::Sector],
    _rates: &UpdateRates,
) {
    for s in sectors.iter_mut() {
        // Clamp avail rollover to avoid unbounded growth
        if s.avail > 1000 { s.avail = 1000; }
    }
}

/// Turn every stopped sector back on (finish.c sets `sct_off = 0` for all
/// sectors each update). Sectors are stopped by takeover, so without this
/// a captured sector never works, builds efficiency or produces again.
pub(crate) fn clear_sector_stops(sectors: &mut [empire_types::sector::Sector]) {
    for s in sectors.iter_mut() {
        s.off = false;
    }
}

// ── Nation level production (nat.c) ──────────────────────────────────────────

/// Accumulate tech/res/edu/hap for all active nations.
/// Mirrors prod_nat() in src/lib/update/nat.c
pub(crate) fn prod_nat(
    nations: &mut [empire_types::nation::Nation],
    budgets: &mut [Budget],
    etu: i32,
    rates: &UpdateRates,
) {
    for nat in nations.iter_mut() {
        if nat.status < NatStatus::Active { continue; }
        let own = nat.cnum as usize;
        let b = &budgets[own];
        let pop = (b.oldowned_civs + 1) as f64;

        // hap_edu: more educated people want more happiness
        let hap_edu = {
            let e = nat.education;
            1.5 - (e + 10.0) / (e + 20.0)
        };

        // Per-ETU production of happiness and education from sector budgets
        let hap_produced = b.level[NatLevel::Happiness as usize]
            * hap_edu * rates.hap_cons as f64 / (pop * etu as f64);
        let edu_produced = b.level[NatLevel::Education as usize]
            * rates.edu_cons as f64 / (pop * etu as f64);

        let hap_produced = limit_level(hap_produced, NatLevel::Happiness, rates, true);
        let edu_produced = limit_level(edu_produced, NatLevel::Education, rates, true);

        // Moving average: weight old value by hap_avg/edu_avg ETUs
        nat.happiness  = (nat.happiness  * rates.hap_avg as f64 + hap_produced * etu as f64)
                       / (rates.hap_avg as f64 + etu as f64);
        nat.education  = (nat.education  * rates.edu_avg as f64 + edu_produced * etu as f64)
                       / (rates.edu_avg as f64 + etu as f64);

        // Tech and research accumulate (logarithm-limited above easy_tech)
        let tlev = limit_level(b.level[NatLevel::Tech as usize],     NatLevel::Tech,     rates, false);
        let rlev = limit_level(b.level[NatLevel::Research as usize], NatLevel::Research, rates, false);
        nat.tech     += tlev;
        nat.research += rlev;

        // Apply money delta
        nat.money = budgets[own].money.round() as i32;
    }
}

/// Apply a logarithmic penalty to levels above the "easy" threshold.
/// Mirrors limit_level() in src/lib/update/nat.c
fn limit_level(level: f64, lev_type: NatLevel, rates: &UpdateRates, is_avg: bool) -> f64 {
    let (easy, log_base) = match lev_type {
        NatLevel::Tech      => (rates.easy_tech as f64, rates.tech_log_base as f64),
        NatLevel::Research  => (0.75f64, 2.0),
        NatLevel::Education => (5.0f64, 4.0),
        NatLevel::Happiness => (5.0f64, 6.0),
    };

    if level <= easy { return level; }

    let above_easy = level - easy;
    let above = if is_avg {
        above_easy / logx(log_base + above_easy, log_base)
    } else {
        logx(above_easy + 1.0, log_base)
    };
    let above = above.min(250.0);
    easy + above.max(0.0)
}

fn logx(d: f64, base: f64) -> f64 {
    if base == 1.0 { d } else { d.log10() / base.log10() }
}

// ── Age levels (age.c) ────────────────────────────────────────────────────────

/// Age tech/research by level_age_rate, and pull weak nations toward the best.
/// Mirrors age_levels() in src/lib/update/age.c
fn age_levels(
    nations: &mut [empire_types::nation::Nation],
    etu: i32,
    rates: &UpdateRates,
) {
    let mut best_tech = 0.0f64;
    let mut best_res  = 0.0f64;

    for nat in nations.iter_mut() {
        if nat.status != NatStatus::Active { continue; }
        if nat.tech     > best_tech { best_tech = nat.tech; }
        if nat.research > best_res  { best_res  = nat.research; }

        if rates.level_age_rate != 0.0 {
            let decay = |level: f64| level * etu as f64 / (100.0 * rates.level_age_rate as f64);
            nat.research -= decay(nat.research);
            nat.tech     -= decay(nat.tech);
        }

        // Age the reserve (1% per 24 ETUs)
        nat.reserve = round_avg(nat.reserve as f64 * (1.0 - etu as f64 / 2400.0)) as i32;
    }

    // Pull nations far below best up slightly
    let floor_tech = best_tech / 5.0;
    let floor_res  = best_res  / 5.0;
    for nat in nations.iter_mut() {
        if nat.status < NatStatus::Sanct || nat.status == NatStatus::Deity { continue; }
        if nat.tech     < floor_tech && rand_chance(0.2) {
            nat.tech     += (floor_tech - nat.tech) / 3.0;
        }
        if nat.research < floor_res && rand_chance(0.2) {
            nat.research += (floor_res - nat.research) / 3.0;
        }
    }
}

// ── Utilities ─────────────────────────────────────────────────────────────────

/// Round to nearest, breaking ties by chance so that repeated rounding is
/// unbiased.  ref: roundavg() in the reference implementation.
pub(crate) fn round_avg(v: f64) -> i32 {
    let floor = v as i32;
    let frac = v - floor as f64;
    if rand_f64() < frac { floor + 1 } else { floor }
}

fn rand_chance(p: f64) -> bool {
    rand_f64() < p
}

fn rand_f64() -> f64 {
    // Minimal LCG — good enough for non-security probabilistic events.
    // Phase 4 will wire in a seeded PRNG per-sector for reproducible tests.
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(12345);
    let s = STATE.fetch_add(6364136223846793005, Ordering::Relaxed)
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    STATE.store(s, Ordering::Relaxed);
    (s >> 11) as f64 / (1u64 << 53) as f64
}


#[cfg(test)]
mod worker_tests {
    //! Utility workers: hired labor, paid a wage, never born.  Empire 5.
    use super::*;
    use empire_types::commodity::Inventory;
    use empire_types::nation::{NatFlags, Nation};
    use empire_types::sector::{DistEntry, Sector};

    fn sector(own: u8, civ: i16, mil: i16, uw: i16) -> Sector {
        let mut s = Sector { seqno: Default::default(),
            uid: 0, own, x: 0, y: 0,
            sector_type: SectorType::Agri, effic: 50, mobil: 0,
            off: false, loyal: 0, terr: [0; 4], dterr: 0,
            dist_x: 0, dist_y: 0, avail: 0, flags: 0, elev: 0,
            work: 100, coastal: false, new_type: SectorType::Agri,
            min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0,
            old_own: own, che: 0, che_target: 0,
            road: 0, rail: 0, defense: 0,
            items: Inventory::zero(),
            del: [DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        };
        s.items.set(Item::Civil, civ);
        s.items.set(Item::Milit, mil);
        s.items.set(Item::Uw, uw);
        s.items.set(Item::Food, 9999);
        s
    }

    fn nation(cnum: u8, money: i32) -> Nation {
        Nation {
            uid: cnum as i32, cnum, status: NatStatus::Active,
            flags: NatFlags::empty(),
            name: format!("n{cnum}"), representative: String::new(),
            host_addr: String::new(), user_id: String::new(),
            xcap: 0, ycap: 0, xorg: 0, yorg: 0,
            money, reserve: 0,
            tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
            login_count: 0, tele_cnt: 0,
            passwd_hash: String::new(), last_login: 0, last_logout: 0,
            ann_cnt: 0, last_ann_read: 0, news_time: 0,
            btu: 640, btu_tick: 0, timeused: 0,
        }
    }

    fn test_ship(own: u8, ship_type: i8) -> empire_types::ship::Ship {
        empire_types::ship::Ship { seqno: Default::default(),
            uid: 1, own, x: 0, y: 0, ship_type,
            effic: 100, mobil: 0, off: false, tech: 0,
            fleet: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            items: Inventory::zero(), pstage: 0, ptime: 0, access: 0,
            name: String::new(),
            orig_x: 0, orig_y: 0, orig_own: own,
            retreat_flags: empire_types::ship::RetreatFlags::empty(), retreat_path: String::new(),
        }
    }

    #[test]
    fn sector_workers_cost_a_wage_and_pay_no_tax() {
        let rates = UpdateRates::default();
        let mut budgets = vec![Budget::default(); MAX_NATIONS + 1];
        let mut sectors = vec![sector(1, 0, 10, 100)];
        prepare_sects(&mut sectors, &mut budgets, &[nation(1, 1_000_000)], 60, &rates, false);
        // 100 workers x 60 ETU x 2 x military pay = -$1000, regardless of effic.
        assert!((budgets[1].uw.money - 100.0 * 60.0 * rates.money_uw).abs() < 1e-6);
        assert!(budgets[1].uw.money < -999.0);
        assert_eq!(budgets[1].civ.money, 0.0);
    }

    #[test]
    fn workers_have_no_children() {
        let rates = UpdateRates::default();
        let mut s = sector(1, 0, 0, 500);
        do_feed(&mut s, 60, &rates, false);
        assert_eq!(s.items.get(Item::Uw), 500);
    }

    #[test]
    fn workers_on_ships_are_paid_too() {
        let rates = UpdateRates::default();
        let mut budgets = vec![Budget::default(); MAX_NATIONS + 1];
        let mut ship = test_ship(1, 2);
        ship.items.set(Item::Uw, 50);
        pay_unit_workers(&[ship], &[], &mut budgets, 60, &rates);
        assert_eq!(budgets[1].uw.count, 50);
        assert!((budgets[1].uw.money - 50.0 * 60.0 * rates.money_uw).abs() < 1e-6);
    }

    #[test]
    fn unpaid_workers_quit_only_the_broke_nation() {
        let nats = [nation(1, -5), nation(2, 100)];
        let mut sectors = vec![sector(1, 100, 0, 300), sector(2, 100, 0, 200)];
        let mut ship = test_ship(1, 2);
        ship.items.set(Item::Uw, 40);
        let mut ships = vec![ship];
        let lost = unpaid_workers_quit(&nats, &mut sectors, &mut ships, &mut []);
        assert_eq!(lost, vec![(1, 340)]);
        assert_eq!(sectors[0].items.get(Item::Uw), 0);
        assert_eq!(ships[0].items.get(Item::Uw), 0);
        assert_eq!(sectors[1].items.get(Item::Uw), 200, "a solvent nation keeps its workers");
        assert_eq!(sectors[0].items.get(Item::Civil), 100, "civilians don't quit");
    }

    #[test]
    fn crews_eat_and_starve_like_441() {
        let rates = UpdateRates::default();
        // 1000 people eat 30 food in 60 ETU.
        let mut fed = test_ship(1, 2);
        fed.items.set(Item::Civil, 600);
        fed.items.set(Item::Milit, 400);
        fed.items.set(Item::Food, 100);
        // No food: half of everyone aboard starves, workers first.
        let mut hungry = test_ship(1, 2);
        hungry.uid = 2;
        hungry.items.set(Item::Uw, 100);
        hungry.items.set(Item::Civil, 300);
        hungry.items.set(Item::Milit, 200);
        let mut ships = vec![fed, hungry];
        let report = feed_units(&mut ships, &mut [], 60, &rates);
        assert_eq!(ships[0].items.get(Item::Food), 70);
        assert_eq!(ships[0].items.get(Item::Civil), 600);
        assert_eq!(ships[1].items.get(Item::Uw), 0);
        assert_eq!(ships[1].items.get(Item::Civil), 100);
        assert_eq!(ships[1].items.get(Item::Milit), 200);
        assert_eq!(report[&1], vec!["300 starved on cargo ship #2".to_string()]);
    }

    #[test]
    fn a_ship_takes_food_its_land_units_can_spare() {
        let rates = UpdateRates::default();
        let mut ship = test_ship(1, 2);
        ship.items.set(Item::Milit, 1000);
        let mut ships = vec![ship];
        let mut unit = empire_types::land::LandUnit { seqno: Default::default(),
            uid: 7, own: 1, x: 0, y: 0, land_type: 0, effic: 100, mobil: 0,
            off: false, tech: 0, army: ' ', opx: 0, opy: 0, mission: 0,
            mission_radius: 0, ship: 1, harden: 0, retreat: 0,
            retreat_flags: empire_types::ship::RetreatFlags::empty(),
            retreat_path: String::new(), scar: 0, items: Inventory::zero(),
            pstage: 0, ptime: 0, carried_by_land: -1, access: 0,
        };
        unit.items.set(Item::Milit, 100);  // eats 3
        unit.items.set(Item::Food, 50);
        let mut units = vec![unit];
        let report = feed_units(&mut ships, &mut units, 60, &rates);
        assert!(report.is_empty(), "nobody starves: {report:?}");
        // The ship needed 30 and took them; the unit kept what it eats.
        assert_eq!(ships[0].items.get(Item::Food), 0);
        assert_eq!(units[0].items.get(Item::Food), 17);
    }

    #[test]
    fn workers_alone_dont_hold_a_sector() {
        let mut s = sector(1, 0, 0, 300);
        check_pop_loss(&mut s);
        assert_eq!(s.own, 0);
        assert_eq!(s.items.get(Item::Uw), 0);
    }
}
