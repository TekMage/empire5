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
// Ported from: src/lib/commands/scra.c

// "scrap" command — destroy a ship, plane, or land unit and recover
// some of its build materials into the sector it's standing in.
//
// Usage: scrap s <ship-spec> [force]
//        scrap p <plane-spec>
//        scrap l <land-spec> [force]
//
// Ships must be in a friendly harbor at >=60% efficiency; planes in a
// friendly airfield at >=60% efficiency; land units in a friendly
// sector (same-owner, matching this codebase's existing "friendly"
// simplification elsewhere -- see fly.rs/recon_cmd.rs). Recovers 2/3
// of the unit's lcm/hcm build cost, scaled by its current efficiency --
// this codebase's build-cost model only tracks lcm/hcm (see build.rs),
// so that's all that comes back, unlike 4.4.1's full per-item vector.
//
// Everything else is shared with 'scuttle': see scuttle_cmd.rs.

use super::ctx::CmdCtx;
use super::scuttle_cmd::{run_as, How};

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    run_as(How::Scrap, args, ctx).await
}
