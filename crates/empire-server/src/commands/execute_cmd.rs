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
// Ported from: src/lib/player/player.c  (c_execute)

// "execute" command — run a local client-side script file.
//
// Usage: execute <filename>
//   execute /path/to/script.emp
//
// This sends a C_EXECUTE protocol message (id=12) to the client with the
// given filename.  The client opens that file locally and feeds each line
// back to the server as commands, allowing scripted sessions.
//
// This is the standard Empire mechanism for batch operations.  Write a
// script on the client machine, connect to the server, and run:
//   execute /Users/me/scripts/my_script.emp
//
// Protocol: the server sends "c <filename>\n" (C_EXECUTE = 0xC).  The C
// client parses ids with strtol(..., 36) (client/expect.c parseid), so the
// id must be written in base 36: "c", not "12" (which it reads as 38 and
// prints as plain text).  The client opens the file and switches input to
// it; each line is dispatched normally, and at end of file it sends "ctld",
// which session.rs answers with "Execute : terminated".

use super::ctx::CmdCtx;

pub async fn run(args: &str, _ctx: &CmdCtx<'_>) -> String {
    let filename = args.trim();
    if filename.is_empty() {
        return "10 Usage: execute <filename>\n".to_string();
    }
    // C_EXECUTE (0xC), written in base 36 as the client expects.  The
    // client opens `filename` locally and feeds its lines back as commands.
    format!("c {filename}\n")
}
