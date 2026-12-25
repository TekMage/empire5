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

// Per-command execution context.
// Replaces the C server's `struct player *player` global that every command
// reads.  Fields match what commands need: identity, DB handle, world dims.

use empire_types::Nation;
use empire_types::coords::Coord;
use empire_db::Db;
use empire_config::Config;
use crate::subs::geo;
use crate::state::GameState;

use std::future::Future;
use std::pin::Pin;

/// Asks the player a question in the middle of a command and reads the
/// answer.  ref: prmptrd() in src/lib/subs/pr.c
pub trait Asker: Send + Sync {
    /// Send `pre` (protocol lines the command has printed so far, may be
    /// empty), then `prompt` as a C_FLUSH line, and return the player's
    /// answer.  None when the player aborted or the connection is gone.
    fn ask<'b>(&'b self, pre: &'b str, prompt: &'b str)
        -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'b>>;
}

/// Context threaded through every command handler.
pub struct CmdCtx<'a> {
    /// Country number of the issuing player.
    pub cnum: u8,
    /// Nation record of the issuing player (loaded once per command).
    pub nat: Nation,
    /// True if the player has deity (administrator) privileges.
    pub is_deity: bool,
    /// DB handle shortcut (same as &state.db; kept for ergonomics).
    pub db: &'a Db,
    /// Full game state — needed by enable/disable/shutdown commands.
    pub state: &'a GameState,
    /// Server configuration — needed by show updates and other commands.
    pub config: &'a Config,
    /// World width in sectors.
    pub world_x: i32,
    /// World height in sectors.
    pub world_y: i32,
    /// ETU per update cycle (from config).
    pub etu: i32,
    /// The player's connection, for commands that ask a question.  None
    /// when nobody can answer; questions then get "no".
    pub asker: Option<&'a dyn Asker>,
}

impl<'a> CmdCtx<'a> {
    /// Ask a yes/no question.  `pre` is output to send first; it is
    /// cleared.  ref: askyn() in src/lib/subs/askyn.c
    pub async fn askyn(&self, pre: &mut String, prompt: &str) -> bool {
        let Some(asker) = self.asker else { return false };
        let mut before = std::mem::take(pre);
        loop {
            let Some(answer) = asker.ask(&before, prompt).await else {
                return false; // assume no if aborted
            };
            match answer.trim_start().chars().next() {
                Some('y') | Some('Y') => return true,
                Some('n') | Some('N') => return false,
                _ => before = "1 You must answer either yes or no!\n".to_string(),
            }
        }
    }

    /// Would taking `amount` of `item` out of `sect` abandon it, and if so,
    /// does the player really want that?  ref: abandon_askyn() in
    /// src/lib/subs/control.c
    pub async fn abandon_askyn(
        &self,
        pre: &mut String,
        sect: &empire_types::sector::Sector,
        item: empire_types::commodity::Item,
        amount: i32,
    ) -> bool {
        let units = empire_db::land_units::get_at_xy(self.db, sect.x, sect.y)
            .await.unwrap_or_default();
        if !crate::subs::control::would_abandon(sect, Some(item), amount, &units, &[]) {
            return true;
        }
        let prompt = format!("Do you really want to abandon {} [yn]? ",
                             self.format_xy(sect.x, sect.y));
        // Other players' commands ran while we waited for the answer.
        self.askyn(pre, &prompt).await && self.check_sect_ok(pre, sect).await
    }

    /// Is our copy of `sect` still what the database holds?  For use
    /// after a question, when other commands have had their turn.
    /// ref: check_sect_ok() in src/lib/subs/check.c
    pub async fn check_sect_ok(&self, pre: &mut String, sect: &empire_types::sector::Sector) -> bool {
        let cur = empire_db::current_seqno(self.db, "sectors", sect.uid as i64)
            .await.ok().flatten();
        if cur == Some(sect.seqno.get()) {
            return true;
        }
        pre.push_str(&format!("1 Sector {} has changed!\n", self.format_xy(sect.x, sect.y)));
        false
    }

    /// Format absolute coordinates as "x,y" relative to the player's origin.
    pub fn format_xy(&self, x: Coord, y: Coord) -> String {
        geo::format_xy(&self.nat, x, y, self.world_x, self.world_y)
    }

    /// The same place as country `cnum` sees it, for telling others.
    /// Never give a player anybody else's coordinates, nor the map's own.
    pub async fn xy_for(&self, cnum: u8, x: Coord, y: Coord) -> String {
        match empire_db::nations::get_by_cnum(self.db, cnum).await {
            Ok(Some(n)) => geo::format_xy(&n, x, y, self.world_x, self.world_y),
            _ => "?,?".to_string(),
        }
    }

    /// Convert player-relative x to absolute.
    pub fn x_abs(&self, rel_x: Coord) -> Coord {
        geo::x_abs(&self.nat, rel_x, self.world_x)
    }

    /// Convert player-relative y to absolute.
    pub fn y_abs(&self, rel_y: Coord) -> Coord {
        geo::y_abs(&self.nat, rel_y, self.world_y)
    }

    /// Convert absolute x to player-relative.
    pub fn x_rel(&self, abs_x: Coord) -> Coord {
        geo::x_rel(&self.nat, abs_x, self.world_x)
    }

    /// Convert absolute y to player-relative.
    pub fn y_rel(&self, abs_y: Coord) -> Coord {
        geo::y_rel(&self.nat, abs_y, self.world_y)
    }
}
