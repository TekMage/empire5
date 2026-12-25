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
// Ported from: src/lib/player/ (player session state machine)
// Known contributors to the original:
//    Dave Pare, 1986, 1994
//    Steve McClure, 1998-2000
//    Ron Koenderink, 2004-2009
//    Markus Armbruster, 2004-2020

// Per-player session handler.
//
// Each accepted TCP connection spawns one Tokio task running handle().
// The session progresses:
//
//   Connecting → Authenticating → Playing → Disconnecting
//
// Pre-login commands (from src/lib/player/login.c):
//   client <id...>         — record client identification
//   user <name>            — set Unix userid
//   coun <country-name>    — look up cnum by name
//   pass <password>        — verify password for current cnum
//   play [user [coun [pw]]]— all-in-one: set user+coun+pw, enter Playing
//   options [key=val...]   — set session options (utf-8)
//   kill                   — disconnect a duplicate session for same cnum
//   quit                   — close connection
//
// After successful play:
//   Server sends C_INIT with protocol version (CLIENTPROTO = 2)
//   Shows MOTD / last-login info, then enters the command loop.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

use empire_config::Config;
use empire_db::nations;

use crate::journal::Journal;
use crate::state::{GameState, SessionInfo, SessionRegistry};
use crate::error::ServerResult;
use crate::commands::dispatch;
use crate::protocol::{self, code, CLIENT_PROTO, MAX_LINE};
use crate::subs::timeused;

/// Per-session mutable state accumulated during the pre-login phase.
struct LoginCtx {
    cnum: Option<u8>,
    authenticated: bool,
    user_id: String,
    client_id: String,
    utf8: bool,
}

impl LoginCtx {
    fn new() -> Self {
        LoginCtx {
            cnum: None,
            authenticated: false,
            user_id: String::new(),
            client_id: String::new(),
            utf8: false,
        }
    }
}

pub async fn handle(
    socket: TcpStream,
    peer: SocketAddr,
    state: Arc<RwLock<GameState>>,
    sessions: Arc<SessionRegistry>,
    journal: Arc<Journal>,
    config: Arc<Config>,
    conn_id: u64,
) -> ServerResult<()> {
    socket.set_nodelay(true)?;
    let (reader, writer) = socket.into_split();
    // The client protocol is ASCII; see ascii_out for why this matters.
    let mut writer = crate::ascii_out::AsciiWriter::new(writer);
    let mut lines = BufReader::new(reader).lines();

    let host_addr = peer.ip().to_string();
    let thread_name = format!("Session-{conn_id}");

    // C_INIT greeting — "Empire server ready"
    // Mirrors: pr_id(player, C_INIT, "Empire server ready\n") in player_login()
    writer.write_all(
        protocol::response(code::INIT, "Empire server ready").as_bytes()
    ).await?;

    let mut ctx = LoginCtx::new();

    // ── Pre-login command loop ────────────────────────────────────────────────
    loop {
        let raw = match lines.next_line().await? {
            Some(l) => l,
            None => {
                // Client disconnected before logging in
                return Ok(());
            }
        };
        let line = raw.trim().to_string();
        if line.is_empty() { continue; }
        if line.len() > MAX_LINE {
            send(&mut writer, code::BADCMD, "line too long").await?;
            continue;
        }

        debug!(%peer, cmd = %line, "pre-login");
        journal.input(&thread_name, &line);

        let parts: Vec<&str> = line.splitn(10, ' ').collect();
        let cmd = parts[0].to_lowercase();

        match cmd.as_str() {
            "client" => {
                // client <id...>  — record client identification string
                ctx.client_id = parts[1..].join(" ");
                send(&mut writer, code::CMDOK,
                     &format!("talking to {}", ctx.client_id)).await?;
            }

            "user" => {
                // user <name>  — set Unix userid
                match parts.get(1) {
                    Some(name) => {
                        ctx.user_id = name.to_string();
                        send(&mut writer, code::CMDOK,
                             &format!("hello {}", ctx.user_id)).await?;
                    }
                    None => send(&mut writer, code::BADCMD,
                                "Usage: user <name>").await?,
                }
            }

            "coun" => {
                // coun <country-name>  — look up cnum, clear authenticated
                match parts.get(1) {
                    Some(name) => {
                        let gs = state.read().await;
                        let found = nations::natbyname(&gs.db, name).await;
                        drop(gs);
                        match found {
                            Ok(Some(nat)) => {
                                ctx.cnum = Some(nat.cnum);
                                ctx.authenticated = false;
                                send(&mut writer, code::CMDOK,
                                     &format!("country name {name}")).await?;
                            }
                            Ok(None) => {
                                send(&mut writer, code::CMDERR,
                                     &format!("country {name} does not exist")).await?;
                            }
                            Err(e) => {
                                warn!(error=%e, "natbyname db error");
                                send(&mut writer, code::CMDERR, "database error").await?;
                            }
                        }
                    }
                    None => send(&mut writer, code::BADCMD,
                                "Usage: coun <country>").await?,
                }
            }

            "pass" => {
                // pass [<password>]  — verify password for current cnum.
                // A missing argument is treated as an empty password so that
                // clients which trim trailing whitespace from "pass " can
                // still authenticate nations whose passwd_hash is unset.
                let pw = parts.get(1).copied().unwrap_or("");
                match ctx.cnum {
                    None => {
                        send(&mut writer, code::CMDERR, "need country first").await?;
                    }
                    Some(cnum) => {
                        let gs = state.read().await;
                        let ok = nations::verify_passwd(&gs.db, cnum, pw).await;
                        drop(gs);
                        match ok {
                            Ok(true) => {
                                ctx.authenticated = true;
                                send(&mut writer, code::CMDOK, "password ok").await?;
                            }
                            Ok(false) => {
                                warn!(%peer, cnum, "bad password");
                                send(&mut writer, code::CMDERR,
                                     "password bad, logging entry").await?;
                            }
                            Err(e) => {
                                warn!(error=%e, "verify_passwd db error");
                                send(&mut writer, code::CMDERR, "database error").await?;
                            }
                        }
                    }
                }
            }

            "play" => {
                // play [user [country [password]]]
                // All-in-one login; then transitions to Playing state.
                let mut ap = parts.iter().skip(1).copied();

                if let Some(u) = ap.next() { ctx.user_id = u.to_string(); }

                if let Some(cname) = ap.next() {
                    let gs = state.read().await;
                    let found = nations::natbyname(&gs.db, cname).await;
                    drop(gs);
                    match found {
                        Ok(Some(nat)) => { ctx.cnum = Some(nat.cnum); }
                        Ok(None) => {
                            send(&mut writer, code::CMDERR,
                                 &format!("country {cname} does not exist")).await?;
                            continue;
                        }
                        Err(e) => {
                            warn!(error=%e, "natbyname db error");
                            send(&mut writer, code::CMDERR, "database error").await?;
                            continue;
                        }
                    }
                }

                if let Some(pw) = ap.next() {
                    match ctx.cnum {
                        None => {
                            send(&mut writer, code::CMDERR, "need country first").await?;
                            continue;
                        }
                        Some(cnum) => {
                            let gs = state.read().await;
                            let ok = nations::verify_passwd(&gs.db, cnum, pw).await;
                            drop(gs);
                            match ok {
                                Ok(true) => { ctx.authenticated = true; }
                                Ok(false) => {
                                    warn!(%peer, cnum, "bad password in play");
                                    send(&mut writer, code::CMDERR,
                                         "password bad, logging entry").await?;
                                    continue;
                                }
                                Err(e) => {
                                    warn!(error=%e, "verify_passwd db error");
                                    send(&mut writer, code::CMDERR, "database error").await?;
                                    continue;
                                }
                            }
                        }
                    }
                }

                // May play?
                match ctx.cnum {
                    None => {
                        send(&mut writer, code::CMDERR,
                             "need country and password").await?;
                        continue;
                    }
                    Some(cnum) if !ctx.authenticated => {
                        send(&mut writer, code::CMDERR,
                             &format!("need country and password (cnum={cnum})")).await?;
                        continue;
                    }
                    Some(cnum) => {
                        // Check if cnum is already in a Playing session
                        if let Some(other) = sessions.get(cnum) {
                            send(&mut writer, code::EXIT,
                                 &format!("country in use by {}@{}",
                                          other.user_id, other.host_addr)).await?;
                            return Ok(());
                        }

                        // Register this session
                        let info = SessionInfo {
                            cnum,
                            host_addr: host_addr.clone(),
                            user_id: ctx.user_id.clone(),
                            thread_name: thread_name.clone(),
                        };
                        if !sessions.try_enter(info) {
                            send(&mut writer, code::EXIT, "country in use").await?;
                            return Ok(());
                        }

                        // Protocol handshake — C_INIT with protocol version
                        // Mirrors: pr_id(player, C_INIT, "%d\n", CLIENTPROTO)
                        writer.write_all(
                            protocol::response(code::INIT, &CLIENT_PROTO.to_string()).as_bytes()
                        ).await?;

                        // Minutes played today: zero again after midnight,
                        // and no login past the daily limit.
                        // ref: update_timeused_login(), may_play_now()
                        let now = unix_now();
                        let mut lasttime = now;
                        {
                            let gs = state.read().await;
                            match timeused::login(&gs.db, cnum, now, &mut lasttime).await {
                                Ok(Some(nat)) if !timeused::within_limit(&nat, &config) => {
                                    drop(gs);
                                    let _ = writer.write_all(
                                        protocol::data_line(timeused::LIMIT_MSG).as_bytes()
                                    ).await;
                                    sessions.leave(cnum);
                                    let _ = writer.write_all(
                                        protocol::response(code::EXIT, "Goodbye").as_bytes()
                                    ).await;
                                    return Ok(());
                                }
                                Ok(_) => {}
                                Err(e) => warn!(cnum, error = %e, "timeused at login failed"),
                            }
                        }

                        // Persist login metadata
                        {
                            let gs = state.read().await;
                            let _ = nations::record_login(
                                &gs.db, cnum, &host_addr, &ctx.user_id, now
                            ).await;
                        }

                        info!(%peer, cnum, user_id = %ctx.user_id,
                              "Logged in");
                        journal.login(&thread_name, cnum, &host_addr, &ctx.user_id);

                        // Enter Playing state
                        let result = playing_loop(
                            &mut lines, &mut writer,
                            peer, cnum, &ctx.user_id, &host_addr,
                            &thread_name,
                            &state, &sessions, &journal, &config,
                            &mut lasttime,
                        ).await;

                        // Cleanup after session ends
                        let now = unix_now();
                        {
                            let gs = state.read().await;
                            let _ = nations::record_logout(&gs.db, cnum, now).await;
                            if let Err(e) = timeused::logout(&gs.db, cnum, now, lasttime).await {
                                warn!(cnum, error = %e, "timeused at logout failed");
                            }
                        }
                        journal.logout(&thread_name, cnum);
                        info!(%peer, cnum, "Logged out");
                        sessions.leave(cnum);

                        let _ = writer.write_all(
                            protocol::response(code::EXIT, "Goodbye").as_bytes()
                        ).await;

                        return result;
                    }
                }
            }

            "options" => {
                // options [key=val...]  — session flags
                if parts.len() == 1 {
                    // List current options
                    writer.write_all(
                        protocol::data_line(&format!("utf-8={}", ctx.utf8 as u8)).as_bytes()
                    ).await?;
                    send(&mut writer, code::CMDOK, "").await?;
                } else {
                    for kv in &parts[1..] {
                        if let Some((k, v)) = kv.split_once('=') {
                            match k {
                                "utf-8" => ctx.utf8 = v != "0",
                                _ => {
                                    send(&mut writer, code::BADCMD,
                                         &format!("Option {k} not found")).await?;
                                    // per C source: return RET_FAIL on unknown option
                                    // but we continue here for simplicity
                                }
                            }
                        }
                    }
                    send(&mut writer, code::CMDOK, "Accepted").await?;
                }
            }

            "kill" => {
                // kill  — disconnect duplicate session for same cnum
                match ctx.cnum {
                    None => send(&mut writer, code::CMDERR,
                                "need country and password").await?,
                    Some(_) if !ctx.authenticated =>
                        send(&mut writer, code::CMDERR,
                             "need country and password").await?,
                    Some(cnum) => {
                        match sessions.get(cnum) {
                            None => {
                                send(&mut writer, code::EXIT,
                                     "country not in use").await?;
                                return Ok(());
                            }
                            Some(other) => {
                                // Mark the other session for shutdown via registry eviction.
                                // The other task will notice its cnum is gone on next
                                // status check (Phase 3 will add a proper abort channel).
                                sessions.leave(cnum);
                                send(&mut writer, code::EXIT,
                                     &format!("terminated {}@{}'s connection",
                                              other.user_id, other.host_addr)).await?;
                                return Ok(());
                            }
                        }
                    }
                }
            }

            "quit" => {
                let _ = writer.write_all(
                    protocol::response(code::EXIT, "so long...").as_bytes()
                ).await;
                return Ok(());
            }

            _ => {
                send(&mut writer, code::BADCMD,
                     &format!("Command {} not found", parts[0])).await?;
            }
        }
    }
}

// ── Playing state command loop ────────────────────────────────────────────────

async fn playing_loop<R, W>(
    lines: &mut tokio::io::Lines<tokio::io::BufReader<R>>,
    writer: &mut W,
    peer: SocketAddr,
    cnum: u8,
    _user_id: &str,
    _host_addr: &str,
    thread_name: &str,
    state: &Arc<RwLock<GameState>>,
    sessions: &Arc<SessionRegistry>,
    journal: &Arc<Journal>,
    config: &Arc<Config>,
    lasttime: &mut i64,
) -> ServerResult<()>
where
    R: tokio::io::AsyncRead + Unpin + Send,
    W: AsyncWriteExt + Unpin + Send,
{
    // Show a brief MOTD / last-login notice as C_DATA lines
    // (Phase 5 will load the real MOTD file; this is a placeholder)
    {
        let gs = state.read().await;
        if let Ok(Some(nat)) = empire_db::nations::get_by_cnum(&gs.db, cnum).await {
            if nat.last_login > 0 {
                use chrono::{DateTime, Utc, TimeZone};
                let dt: DateTime<Utc> = Utc.timestamp_opt(nat.last_login, 0)
                    .single().unwrap_or_else(Utc::now);
                writer.write_all(
                    protocol::data_line(
                        &format!("Last connection from: {} at {}",
                                 nat.host_addr, dt.format("%a %b %e %T %Y"))
                    ).as_bytes()
                ).await?;
            }
            // Telegram notification
            if nat.tele_cnt > 0 {
                let msg = if nat.tele_cnt == 1 {
                    "You have a new telegram waiting ...".to_string()
                } else {
                    format!("You have {} new telegrams waiting ...", nat.tele_cnt)
                };
                writer.write_all(protocol::data_line(&msg).as_bytes()).await?;
            }
            // Announcement notification
            if nat.ann_cnt > 0 {
                let msg = if nat.ann_cnt == 1 {
                    "You have 1 new announcement (use 'read w' to view).".to_string()
                } else {
                    format!("You have {} new announcements (use 'read w' to view).", nat.ann_cnt)
                };
                writer.write_all(protocol::data_line(&msg).as_bytes()).await?;
            }
        }
    }

    // BTUs earned while away.  ref: grant_btus() in init_nats()
    {
        let gs = state.read().await;
        if let Err(e) = crate::subs::btu::grant_btus(&gs.db, config, cnum).await {
            warn!(cnum, error = %e, "BTU grant at login failed");
        }
    }

    // Initial prompt
    writer.write_all(prompt(state, cnum).await.as_bytes()).await?;

    // True between an `execute` and the client's "ctld" that ends its file.
    let mut executing = false;

    // Command loop — mirrors player_main() / command() in player.c
    loop {
        let raw = match lines.next_line().await? {
            Some(l) => l,
            None => break, // TCP closed
        };
        let line = raw.trim().to_string();
        if line.is_empty() { continue; }
        if line.len() > MAX_LINE {
            writer.write_all(
                protocol::response(code::BADCMD, "line too long").as_bytes()
            ).await?;
            continue;
        }

        debug!(%peer, cnum, cmd = %line, "command");
        journal.input(thread_name, &line);

        // ref: update_timeused() and may_play_now() in command()
        if !keep_playing(state, config, cnum, lasttime).await {
            writer.write_all(protocol::data_line(timeused::LIMIT_MSG).as_bytes()).await?;
            break;
        }

        let cmd_name = line.split_whitespace().next().unwrap_or("");

        // Verify the session hasn't been killed via the registry
        if sessions.get(cnum).is_none() {
            writer.write_all(
                protocol::data_line("Disconnected by another session").as_bytes()
            ).await?;
            break;
        }

        match cmd_name.to_lowercase().as_str() {
            "quit" | "bye" => break,

            // The client's end-of-input cookie (EOF_COOKIE in client/play.c),
            // sent when a batch file or piped stdin runs out.  As in 4.4.1's
            // recvclient()/c_execute(): it finishes a running execute, and
            // otherwise ends the session, so `empire cnum pw < script` exits.
            "ctld" if line == "ctld" => {
                if executing {
                    executing = false;
                    writer.write_all(protocol::data_line("Execute : terminated").as_bytes()).await?;
                    writer.write_all(prompt(state, cnum).await.as_bytes()).await?;
                } else {
                    writer.write_all(protocol::data_line("Bye-bye").as_bytes()).await?;
                    break;
                }
            }

            // The client's interrupt cookie (INTR_COOKIE): aborts an execute;
            // between commands there is nothing to abort.
            "aborted" if line == "aborted" => {
                if executing {
                    executing = false;
                    writer.write_all(protocol::data_line("Execute : aborted").as_bytes()).await?;
                }
                writer.write_all(prompt(state, cnum).await.as_bytes()).await?;
            }

            _ => {
                if matches!(cmd_name.to_lowercase().as_str(), "execute" | "exec")
                    && line.split_whitespace().nth(1).is_some()
                {
                    executing = true;
                }
                journal.command(thread_name, cmd_name);
                let gs = state.read().await;
                // Wait our turn: commands run one at a time.  The turn is
                // handed back while the command waits on a question.
                let turn = gs.cmd_lock.clone().lock_owned().await;
                let asker = SessionAsker {
                    io: tokio::sync::Mutex::new((&mut *lines, &mut *writer)),
                    journal, thread_name,
                    timeout_secs: config.limits.max_idle.max(1) as u64 * 60,
                    cmd_lock: gs.cmd_lock.clone(),
                    turn: std::sync::Mutex::new(Some(turn)),
                };
                let output = run_command(&line, cmd_name, cnum, &gs, config, Some(&asker)).await;
                drop(asker);
                drop(gs);
                writer.write_all(output.as_bytes()).await?;
                // ref: update_timeused() and may_play_now() in status()
                if !keep_playing(state, config, cnum, lasttime).await {
                    writer.write_all(protocol::data_line(timeused::LIMIT_MSG).as_bytes()).await?;
                    break;
                }
                writer.write_all(prompt(state, cnum).await.as_bytes()).await?;
            }
        }
    }

    Ok(())
}

// ── Questions in the middle of a command ─────────────────────────────────────

/// Lets a running command ask the player something: the question goes
/// out as a C_FLUSH line and the next line in is the answer, as in
/// prmptrd() (src/lib/subs/pr.c).  The answer is None when the player
/// aborts, disconnects, stays silent past max_idle, or an update is
/// waiting to start.
struct SessionAsker<'x, R, W> {
    io: tokio::sync::Mutex<(&'x mut tokio::io::Lines<BufReader<R>>, &'x mut W)>,
    journal: &'x Journal,
    thread_name: &'x str,
    timeout_secs: u64,
    /// The command queue (GameState::cmd_lock) and this command's turn in
    /// it.  Released while the player thinks, so one slow answer doesn't
    /// stall everyone; taken back before the command goes on.  The
    /// command must then re-check anything it read before asking.
    /// ref: the yield in prmptrd() and check_sect_ok() in 4.4.1
    cmd_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    turn: std::sync::Mutex<Option<tokio::sync::OwnedMutexGuard<()>>>,
}

impl<'x, R, W> crate::commands::ctx::Asker for SessionAsker<'x, R, W>
where
    R: tokio::io::AsyncRead + Unpin + Send,
    W: AsyncWriteExt + Unpin + Send,
{
    fn ask<'b>(&'b self, pre: &'b str, prompt: &'b str)
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'b>>
    {
        Box::pin(async move {
            drop(self.turn.lock().unwrap().take());
            let answer = self.ask_unlocked(pre, prompt).await;
            let turn = self.cmd_lock.clone().lock_owned().await;
            *self.turn.lock().unwrap() = Some(turn);
            answer
        })
    }
}

impl<'x, R, W> SessionAsker<'x, R, W>
where
    R: tokio::io::AsyncRead + Unpin + Send,
    W: AsyncWriteExt + Unpin + Send,
{
    async fn ask_unlocked(&self, pre: &str, prompt: &str) -> Option<String> {
        {
            use std::sync::atomic::Ordering;
            let mut io = self.io.lock().await;
            let (lines, writer) = &mut *io;
            let msg = format!("{pre}{}", protocol::response(code::FLUSH, prompt));
            writer.write_all(msg.as_bytes()).await.ok()?;
            let deadline = tokio::time::Instant::now()
                + std::time::Duration::from_secs(self.timeout_secs);
            loop {
                if crate::update::UPDATE_PENDING.load(Ordering::SeqCst) {
                    return None;
                }
                tokio::select! {
                    // next_line() is cancel-safe: nothing is lost when the
                    // timer wins.
                    line = lines.next_line() => {
                        let line = line.ok()??;
                        self.journal.input(self.thread_name, &line);
                        let t = line.trim();
                        if t == "aborted" || t == "ctld" {
                            return None;
                        }
                        return Some(line);
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {
                        if tokio::time::Instant::now() >= deadline {
                            return None;
                        }
                    }
                }
            }
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn send(
    writer: &mut (impl AsyncWriteExt + Unpin),
    code: &str,
    msg: &str,
) -> ServerResult<()> {
    writer.write_all(protocol::response(code, msg).as_bytes()).await?;
    Ok(())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The C_PROMPT line: "<minutes> <btus>", read by the C client's
/// sscanf("%d %d") in servcmd.c.  ref: prprompt()
/// The minutes are those played today (nat_timeused / 60).
async fn prompt(state: &Arc<RwLock<GameState>>, cnum: u8) -> String {
    let gs = state.read().await;
    let (minutes, btu) = match nations::get_by_cnum(&gs.db, cnum).await {
        Ok(Some(n)) => (n.timeused / 60, n.btu),
        _ => (0, 0),
    };
    protocol::response(code::PROMPT, &format!("{minutes} {btu}"))
}

/// Count the time since the last check as played today, and say whether
/// the daily limit lets the session go on.  A database error doesn't end
/// the session.
async fn keep_playing(state: &Arc<RwLock<GameState>>, config: &Config, cnum: u8, lasttime: &mut i64) -> bool {
    let gs = state.read().await;
    match timeused::tick(&gs.db, config, cnum, unix_now(), lasttime).await {
        Ok(ok) => ok,
        Err(e) => {
            warn!(cnum, error = %e, "timeused update failed");
            true
        }
    }
}

/// Run one command, paying for it in BTUs.  ref: dispatch() in dispatch.c
///
/// BTUs earned since the last command are granted first.  A command that
/// costs more than the nation has is refused; deities never run short.
/// The cost is charged when the command ran, whether it succeeded or
/// failed, but not when it only printed its usage (RET_SYN in 4.4.1).
async fn run_command(
    line: &str, cmd_name: &str, cnum: u8, gs: &GameState, config: &Config,
    asker: Option<&dyn crate::commands::ctx::Asker>,
) -> String {
    use crate::subs::btu;
    let cost = btu::btu_cost(&cmd_name.to_lowercase());
    match btu::grant_btus(&gs.db, config, cnum).await {
        Ok(Some(nat)) if cost > 0 && nat.btu < cost && !nat.is_deity() => {
            return protocol::data_line("You don't have the BTUs, bozo");
        }
        Ok(_) => {}
        Err(e) => warn!(cnum, error = %e, "BTU grant failed"),
    }
    let output = dispatch(line, cnum, gs, config, asker).await;
    if cost > 0 && !btu::is_usage(&output) {
        if let Err(e) = nations::charge_btu(&gs.db, cnum, cost).await {
            warn!(cnum, error = %e, "BTU charge failed");
        }
    }
    output
}
