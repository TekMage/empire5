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
// Ported from: src/lib/commands/stop.c (c_start, c_stop)

// "stop" and "start" — stop production and repairs for one update, or
// countermand a stop.
//
// Usage: stop  <sects>                 (legacy form: sectors)
//        stop  <se|sh|p|l> <spec>      sectors, ships, planes, land units
//        start ...                     same forms
//
// A stopped sector gains no efficiency, produces nothing and does no work
// on ships, planes or units there; a stopped unit gains no efficiency.
// Everything is started again at the update (see update::clear_sector_stops
// and the unit production passes), so a stop lasts one update.

use empire_db::{land_units, planes, sectors, ships};
use empire_types::land_chr::LandChr;
use empire_types::plane_chr::PlaneChr;
use empire_types::ship_chr::ShipChr;
use empire_types::coords::Coord;
use super::ctx::CmdCtx;
use super::sector_sel::SectSpec;
use crate::subs::lndsub::land_spec_matches;
use crate::subs::plnsub::plane_spec_matches;
use crate::subs::shpsub::ship_spec_matches;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Sector, Ship, Plane, Land, Nuke }

/// `ef_byname_from()` over {sector, ship, plane, land unit, nuke}: the
/// first type whose name starts with the word given.
fn kind_by_name(word: &str) -> Option<Kind> {
    let w = word.to_ascii_lowercase();
    [("sector", Kind::Sector), ("ship", Kind::Ship), ("plane", Kind::Plane),
     ("land", Kind::Land), ("unit", Kind::Land), ("nuke", Kind::Nuke)]
        .into_iter()
        .find(|(name, _)| name.starts_with(&w))
        .map(|(_, k)| k)
}

pub async fn run_stop(args: &str, ctx: &CmdCtx<'_>) -> String {
    start_stop(args, true, "stop", ctx).await
}

pub async fn run_start(args: &str, ctx: &CmdCtx<'_>) -> String {
    start_stop(args, false, "start", ctx).await
}

async fn start_stop(args: &str, off: bool, cmd: &str, ctx: &CmdCtx<'_>) -> String {
    let args = args.trim();
    let (first, rest) = match args.split_once(char::is_whitespace) {
        Some((a, b)) => (a, b.trim()),
        None => (args, ""),
    };
    if first.is_empty() {
        return format!("1 Usage: {cmd} <sects>  or  {cmd} <sector|ship|plane|land> <spec>\n0 {cmd}\n");
    }

    // Legacy syntax: a first argument that isn't a word is a sector spec.
    let (kind, spec) = if !first.starts_with(|c: char| c.is_ascii_alphabetic()) {
        (Kind::Sector, args)
    } else {
        match kind_by_name(first) {
            Some(k) => (k, rest),
            None => return format!(
                "1 Sectors, ships, planes or land units only!\n0 {cmd}\n"),
        }
    };
    if spec.is_empty() {
        return format!("1 Usage: {cmd} {first} <spec>\n0 {cmd}\n");
    }

    let date = chrono::Local::now().format("%a %b %e %T %Y");
    let body = match kind {
        Kind::Sector => sectors_start_stop(spec, off, ctx).await,
        Kind::Ship   => ships_start_stop(spec, off, ctx).await,
        Kind::Plane  => planes_start_stop(spec, off, ctx).await,
        Kind::Land   => land_start_stop(spec, off, ctx).await,
        // Empire 5 keeps no stop flag for nukes; 4.4.1's does nothing.
        Kind::Nuke   => Err("Stopping nukes doesn't do anything.".to_string()),
    };
    match body {
        Ok(text) => format!("1 {date}\n{text}0 {cmd}\n"),
        Err(e)   => format!("1 {e}\n0 {cmd}\n"),
    }
}

fn header(off: bool, units: bool, ctx: &CmdCtx<'_>) -> String {
    let own = if ctx.is_deity { "own " } else { "" };
    let pad = if ctx.is_deity { "    " } else { "" };
    let cols = if units { "   #         x,y     eff" } else { "  sect        eff" };
    format!("1 {pad}PRODUCTION {}\n1 {own}{cols}\n",
            if off { "STOPPAGE" } else { "STARTING" })
}

fn proff(off: bool) -> &'static str {
    if off { "  will not produce or gain efficiency.\n" }
    else   { "  will be updated normally.\n" }
}

fn plural(n: usize, word: &str) -> String {
    format!("1 {n} {word}{}\n", if n == 1 { "" } else { "s" })
}

async fn sectors_start_stop(spec: &str, off: bool, ctx: &CmdCtx<'_>) -> Result<String, String> {
    let filter = SectSpec::parse(spec, ctx).await?;
    let mut all = sectors::get_all(ctx.db).await.map_err(|e| format!("database error: {e}"))?;
    all.sort_by_key(|s| (s.y, s.x));

    let mut out = String::new();
    let mut n = 0usize;
    for mut s in all {
        if s.own == 0 || (s.own != ctx.cnum && !ctx.is_deity) { continue; }
        if !filter.matches(&s, ctx.world_x, ctx.world_y) { continue; }
        if s.off == off { continue; }
        if n == 0 { out.push_str(&header(off, false, ctx)); }
        n += 1;
        let own = if ctx.is_deity { format!("{:3} ", s.own) } else { String::new() };
        let newdes = if s.new_type != s.sector_type { s.new_type.mnemonic() } else { ' ' };
        out.push_str(&format!("1 {own}{:>9} {}{}{:4}%{}",
            ctx.format_xy(s.x, s.y), s.sector_type.mnemonic(), newdes, s.effic, proff(off)));
        s.off = off;
        sectors::put(ctx.db, &s).await.map_err(|e| format!("database error: {e}"))?;
    }
    if n == 0 { return Err(format!("{spec}: No sector(s)")); }
    out.push_str(&plural(n, "sector"));
    Ok(out)
}

fn unit_row(off: bool, own: u8, uid: i32, sname: &str, x: Coord, y: Coord,
            effic: i8, ctx: &CmdCtx<'_>) -> String {
    let own = if ctx.is_deity { format!("{own:3} ") } else { String::new() };
    format!("1 {own}{uid:4} {sname:<4.4} {:>9}{effic:4}%{}", ctx.format_xy(x, y), proff(off))
}

fn finish_units(out: String, n: usize, spec: &str, word: &str) -> Result<String, String> {
    if n == 0 { return Err(format!("{spec}: No {word}(s)")); }
    Ok(out + &plural(n, word))
}

async fn ships_start_stop(spec: &str, off: bool, ctx: &CmdCtx<'_>) -> Result<String, String> {
    let all = ships::get_all(ctx.db).await.map_err(|e| format!("database error: {e}"))?;
    let chrs = ShipChr::all();
    let (mut out, mut n) = (String::new(), 0usize);
    for mut u in all {
        if u.own == 0 || (u.own != ctx.cnum && !ctx.is_deity) { continue; }
        if !ship_spec_matches(spec, &u) || u.off == off { continue; }
        if n == 0 { out.push_str(&header(off, true, ctx)); }
        n += 1;
        let sname = chrs.get(u.ship_type as usize).map_or("?", |c| c.sname);
        out.push_str(&unit_row(off, u.own, u.uid, sname, u.x, u.y, u.effic, ctx));
        u.off = off;
        ships::put(ctx.db, &u).await.map_err(|e| format!("database error: {e}"))?;
    }
    finish_units(out, n, spec, "ship")
}

async fn planes_start_stop(spec: &str, off: bool, ctx: &CmdCtx<'_>) -> Result<String, String> {
    let all = planes::get_all(ctx.db).await.map_err(|e| format!("database error: {e}"))?;
    let chrs = PlaneChr::all();
    let (mut out, mut n) = (String::new(), 0usize);
    for mut u in all {
        if u.own == 0 || (u.own != ctx.cnum && !ctx.is_deity) { continue; }
        if !plane_spec_matches(spec, &u) || u.off == off { continue; }
        if n == 0 { out.push_str(&header(off, true, ctx)); }
        n += 1;
        let sname = chrs.get(u.plane_type as usize).map_or("?", |c| c.sname);
        out.push_str(&unit_row(off, u.own, u.uid, sname, u.x, u.y, u.effic, ctx));
        u.off = off;
        planes::put(ctx.db, &u).await.map_err(|e| format!("database error: {e}"))?;
    }
    finish_units(out, n, spec, "plane")
}

async fn land_start_stop(spec: &str, off: bool, ctx: &CmdCtx<'_>) -> Result<String, String> {
    let all = land_units::get_all(ctx.db).await.map_err(|e| format!("database error: {e}"))?;
    let chrs = LandChr::all();
    let (mut out, mut n) = (String::new(), 0usize);
    for mut u in all {
        if u.own == 0 || (u.own != ctx.cnum && !ctx.is_deity) { continue; }
        if !land_spec_matches(spec, &u) || u.off == off { continue; }
        if n == 0 { out.push_str(&header(off, true, ctx)); }
        n += 1;
        let sname = chrs.get(u.land_type as usize).map_or("?", |c| c.sname);
        out.push_str(&unit_row(off, u.own, u.uid, sname, u.x, u.y, u.effic, ctx));
        u.off = off;
        land_units::put(ctx.db, &u).await.map_err(|e| format!("database error: {e}"))?;
    }
    finish_units(out, n, spec, "land unit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_words_match_by_prefix() {
        assert!(kind_by_name("se") == Some(Kind::Sector));
        assert!(kind_by_name("s") == Some(Kind::Sector));
        assert!(kind_by_name("sh") == Some(Kind::Ship));
        assert!(kind_by_name("ship") == Some(Kind::Ship));
        assert!(kind_by_name("p") == Some(Kind::Plane));
        assert!(kind_by_name("land") == Some(Kind::Land));
        assert!(kind_by_name("u") == Some(Kind::Land));
        assert!(kind_by_name("n") == Some(Kind::Nuke));
        assert!(kind_by_name("x").is_none());
    }
}
