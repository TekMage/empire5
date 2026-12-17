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
// Ported from: seconds_since_midnight(), update_timeused_login(),
// update_timeused(), enforce_minimum_session_time() and the minutes-per-day
// check of may_play_now() in src/lib/player/empdis.c, as player_main(),
// command() and status() in src/lib/player/player.c use them.

// Time played today: the first number of the prompt, in minutes.
//
// A nation's `timeused` counts the seconds it has been logged in since
// local midnight.  It grows by the time between commands while a player
// is connected, a session shorter than 15 seconds counts as 15, and it is
// zero again on the first login after midnight.  A country over m_m_p_d
// minutes is logged off and can't log in again until midnight.  Deities
// and visitors may always play.

use chrono::{Local, TimeZone, Timelike};

use empire_config::Config;
use empire_db::{nations, Db, DbResult};
use empire_types::nation::{NatStatus, Nation};

/// Shortest session that counts.  ref: enforce_minimum_session_time()
const MIN_SESSION_SECS: i64 = 15;

/// Seconds since local midnight at unix time `now`.
/// ref: seconds_since_midnight()
pub fn seconds_since_midnight(now: i64) -> i64 {
    match Local.timestamp_opt(now, 0).single() {
        Some(t) => t.num_seconds_from_midnight() as i64,
        None => now.rem_euclid(86_400),
    }
}

/// `timeused` at login: zero when the last logout was before midnight.
/// ref: update_timeused_login()
pub fn at_login(timeused: i32, last_logout: i64, now: i64, midnight_secs: i64) -> i32 {
    if now - last_logout > midnight_secs { 0 } else { timeused }
}

/// `timeused` after the `now - lasttime` seconds since it was last brought
/// up to date.  Across midnight only the time since midnight counts.
/// ref: update_timeused()
pub fn advance(timeused: i32, lasttime: i64, now: i64, midnight_secs: i64) -> i32 {
    let dt = now - lasttime;
    let t = if dt > midnight_secs { midnight_secs } else { timeused as i64 + dt };
    t.clamp(0, i32::MAX as i64) as i32
}

/// `timeused` at logout, with a short session padded to 15 seconds.
/// ref: enforce_minimum_session_time()
pub fn min_session(timeused: i32, last_login: i64, last_logout: i64, midnight_secs: i64) -> i32 {
    let dt = (last_logout - last_login).min(midnight_secs);
    if dt < MIN_SESSION_SECS {
        (timeused as i64 + MIN_SESSION_SECS - dt).min(i32::MAX as i64) as i32
    } else {
        timeused
    }
}

/// Whether the daily limit still lets this nation play.
/// ref: the m_m_p_d check in may_play_now()
pub fn within_limit(nat: &Nation, cfg: &Config) -> bool {
    matches!(nat.status, NatStatus::Deity | NatStatus::Visitor)
        || nat.timeused as i64 <= cfg.game.m_m_p_d as i64 * 60
}

/// The message 4.4.1 prints when the limit is reached.
pub const LIMIT_MSG: &str = "Max minutes per day limit exceeded.";

/// Start a session: reset `timeused` if this is the first login since
/// midnight.  Sets `lasttime` and returns the nation as it now stands.
/// ref: update_timeused_login()
pub async fn login(db: &Db, cnum: u8, now: i64, lasttime: &mut i64) -> DbResult<Option<Nation>> {
    *lasttime = now;
    let Some(mut nat) = nations::get_by_cnum(db, cnum).await? else { return Ok(None) };
    let t = at_login(nat.timeused, nat.last_logout, now, seconds_since_midnight(now));
    if t != nat.timeused {
        nations::set_timeused(db, cnum, t).await?;
        nat.timeused = t;
    }
    Ok(Some(nat))
}

/// Bring `timeused` up to `now` and say whether the nation may go on
/// playing.  ref: update_timeused() followed by may_play_now()
pub async fn tick(db: &Db, cfg: &Config, cnum: u8, now: i64, lasttime: &mut i64) -> DbResult<bool> {
    let Some(nat) = nations::get_by_cnum(db, cnum).await? else { return Ok(true) };
    let t = advance(nat.timeused, *lasttime, now, seconds_since_midnight(now));
    *lasttime = now;
    if t != nat.timeused {
        nations::set_timeused(db, cnum, t).await?;
    }
    Ok(within_limit(&Nation { timeused: t, ..nat }, cfg))
}

/// End a session that logged out at `now` (already saved as last_logout).
/// ref: the end of player_main()
pub async fn logout(db: &Db, cnum: u8, now: i64, lasttime: i64) -> DbResult<()> {
    let Some(nat) = nations::get_by_cnum(db, cnum).await? else { return Ok(()) };
    let mut t = advance(nat.timeused, lasttime, now, seconds_since_midnight(now));
    t = min_session(t, nat.last_login, now, seconds_since_midnight(now));
    if t != nat.timeused {
        nations::set_timeused(db, cnum, t).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_resets_after_midnight() {
        // Logged out 2 hours ago, but midnight was only 1 hour ago.
        assert_eq!(at_login(5000, 10_000 - 7200, 10_000, 3600), 0);
        // Logged out 30 minutes ago, still today.
        assert_eq!(at_login(5000, 10_000 - 1800, 10_000, 3600), 5000);
    }

    #[test]
    fn advance_adds_elapsed_time() {
        assert_eq!(advance(100, 1000, 1060, 50_000), 160);
    }

    #[test]
    fn advance_across_midnight_counts_only_today() {
        // 2 hours since the last command, midnight 10 minutes ago.
        assert_eq!(advance(9000, 0, 7200, 600), 600);
    }

    #[test]
    fn short_session_counts_fifteen_seconds() {
        assert_eq!(min_session(100, 1000, 1004, 50_000), 111);
        assert_eq!(min_session(100, 1000, 1020, 50_000), 100);
        // A session that began yesterday counts from midnight.
        assert_eq!(min_session(100, 0, 5000, 10), 105);
    }

    #[test]
    fn limit_spares_deity_and_visitor() {
        let mut cfg = Config::default();
        cfg.game.m_m_p_d = 60;
        let mut nat = Nation {
            uid: 3, cnum: 3, status: NatStatus::Active,
            flags: empire_types::nation::NatFlags::empty(),
            name: "T".into(), representative: String::new(),
            host_addr: String::new(), user_id: String::new(),
            xcap: 0, ycap: 0, xorg: 0, yorg: 0, money: 0, reserve: 0,
            tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
            login_count: 0, tele_cnt: 0, ann_cnt: 0, last_ann_read: 0,
            passwd_hash: String::new(), last_login: 0, last_logout: 0,
            news_time: 0, btu: 640, btu_tick: 0, timeused: 0,
        };
        nat.timeused = 3600;
        assert!(within_limit(&nat, &cfg));
        nat.timeused = 3601;
        assert!(!within_limit(&nat, &cfg));
        nat.status = NatStatus::Deity;
        assert!(within_limit(&nat, &cfg));
        nat.status = NatStatus::Visitor;
        assert!(within_limit(&nat, &cfg));
    }
}
