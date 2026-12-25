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
// Ported from: src/server/main.c
// Known contributors to the original:
//    Dave Pare, 1994
//    Steve McClure, 1996, 1998
//    Doug Hay, 1998
//    Ron Koenderink, 2004-2009
//    Markus Armbruster, 2005-2017

// Empire 5 — async game server entry point.
// Replaces src/server/main.c from empire4.x.
//
// Architecture:
//   - One Tokio task per player connection (replaces cooperative LWP threads)
//   - An update task fires on a configurable interval (replaces SIGALRM + empth_create)
//   - A shared RwLock<GameState> serializes update vs. player commands

mod ascii_out;
mod session;
mod commands;
mod update;
mod marketup;
mod state;
mod error;
mod protocol;
mod journal;
mod line_limit;
mod subs;

use std::path::PathBuf;
use std::sync::Arc;
use clap::Parser;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::{debug, info, warn, error};
use tracing_subscriber::EnvFilter;

use empire_config::{Config, load_or_default};
use empire_db::Db;
use empire_db::nations;
use empire_types::nation::{Nation, NatFlags, NatStatus};
use journal::Journal;
use state::{GameState, SessionRegistry};

#[derive(Parser, Debug)]
#[command(name = "empire-server", about = "Empire 5 game server")]
struct Args {
    /// Path to the TOML configuration file
    #[arg(short, long, default_value = "config/empire.toml")]
    config: PathBuf,

    /// Override the TCP port from config
    #[arg(short, long)]
    port: Option<u16>,

    /// Enable debug logging (sets RUST_LOG=debug if not already set)
    #[arg(short, long)]
    debug: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    // Initialize structured logging (replaces loginit/logerror from log.c)
    let filter = if args.debug {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();

    // Load configuration
    let mut config: Config = load_or_default(&args.config);
    if let Some(port) = args.port {
        config.server.port = port;
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        port = config.server.port,
        data_dir = %config.server.data_dir.display(),
        "Empire 5 server starting"
    );

    // Open database (creates and migrates if new)
    let db_path = config.server.data_dir.join("empire.db");
    std::fs::create_dir_all(&config.server.data_dir)?;
    let db = Db::open(&db_path).await?;
    info!(path = %db_path.display(), "Database ready");

    // Bootstrap deity nation if this world was generated without one
    ensure_deity(&db).await?;
    ensure_passwords(&db, &config).await?;

    // Open the journal (append-only event log at data/journal)
    let journal = Arc::new(Journal::open(&config.server.data_dir)?);
    journal.startup();
    info!(path = %config.server.data_dir.join("journal").display(), "Journal open");

    // Session registry — tracks which cnums are currently playing
    let sessions: Arc<SessionRegistry> = Arc::new(SessionRegistry::new());

    // Shared game state — wrapped in Arc<RwLock> so the update task can
    // take an exclusive write lock while player tasks hold shared read locks.
    let state = Arc::new(RwLock::new(GameState::new(db.clone())));

    // Spawn the update engine
    let update_state = Arc::clone(&state);
    let update_cfg = config.update.clone();
    let update_journal = Arc::clone(&journal);
    let update_config = Arc::new(config.clone());
    let (updates_enabled, force_update, next_update_at) = {
        let gs = state.read().await;
        (Arc::clone(&gs.updates_enabled), Arc::clone(&gs.force_update), Arc::clone(&gs.next_update_at))
    };
    tokio::spawn(async move {
        update::run_update_loop(update_state, update_cfg, update_journal, update_config, updates_enabled, force_update, next_update_at).await;
    });

    // Spawn the market update task (runs every 5 minutes when opt_market is true)
    let market_state = Arc::clone(&state);
    let opt_market = config.game.opt_market;
    tokio::spawn(async move {
        marketup::run_market_loop(market_state, opt_market).await;
    });

    // Bind TCP listener (replaces tcp_listen.c + player_accept thread)
    let host = if config.server.listen_addr.is_empty() {
        "0.0.0.0"
    } else {
        &config.server.listen_addr
    };
    let addr = format!("{host}:{}", config.server.port);
    let listener = TcpListener::bind(&addr).await?;
    info!(addr, "Listening for player connections");

    // Accept loop — one task per connection
    empire_types::sector::set_warehouse_item_max(config.game.warehouse_item_max);
    empire_db::set_strict_writes(config.game.strict_writes);
    let config = Arc::new(config);
    let mut conn_id: u64 = 0;
    let slots = Arc::new(tokio::sync::Semaphore::new(config.limits.max_connections.max(1)));
    loop {
        match listener.accept().await {
            Ok((socket, peer_addr)) => {
                conn_id += 1;
                let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
                    warn!(%peer_addr, conn_id, "Connection refused: max_connections reached");
                    continue;
                };
                info!(%peer_addr, conn_id, "New connection");
                let state = Arc::clone(&state);
                let sessions = Arc::clone(&sessions);
                let journal = Arc::clone(&journal);
                let cfg = Arc::clone(&config);
                tokio::spawn(async move {
                    let _slot = slot;
                    if let Err(e) = session::handle(
                        socket, peer_addr, state, sessions, journal, cfg, conn_id
                    ).await {
                        // Hanging up mid-session is ordinary client behaviour
                        // (abandoned logins, scanners, the container healthcheck),
                        // so keep it out of the warning stream.
                        if error::is_hangup(&e) {
                            debug!(%peer_addr, conn_id, error = %e, "Client hung up");
                        } else {
                            warn!(%peer_addr, conn_id, error = %e, "Session ended with error");
                        }
                    }
                });
            }
            Err(e) => {
                error!(error = %e, "Accept failed");
            }
        }
    }
}

// Create country 0 (POGO deity) if it doesn't exist yet.
// The world generator calls this too, but existing worlds generated before
// deity bootstrap was added need the server to fill the gap at startup.
async fn ensure_deity(db: &Db) -> anyhow::Result<()> {
    if nations::get_by_cnum(db, 0).await?.is_some() {
        return Ok(());
    }
    let deity = Nation {
        uid: 0, cnum: 0,
        status: NatStatus::Deity,
        flags: NatFlags::empty(),
        name: "POGO".to_string(),
        representative: "peter".to_string(),
        host_addr: String::new(),
        user_id: String::new(),
        xcap: 0, ycap: 0,
        xorg: 0, yorg: 0,
        money: 0, reserve: 0,
        tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
        login_count: 0, tele_cnt: 0, ann_cnt: 0, last_ann_read: 0,
        passwd_hash: String::new(),
        last_login: 0, last_logout: 0, news_time: 0,
        btu: 640, btu_tick: 0, timeused: 0,
    };
    nations::put(db, &deity).await?;
    info!("Bootstrapped deity nation POGO (country 0)");
    Ok(())
}

/// See that nobody can walk into a country without a password, above all
/// the deity's.  A deity without one gets the password in the environment
/// variable EMPIRE_DEITY_PASSWORD, or else a random one, written to the
/// file `deity-password` in the data directory.
async fn ensure_passwords(db: &Db, config: &Config) -> anyhow::Result<()> {
    let open: Vec<Nation> = nations::get_all(db).await?.into_iter()
        .filter(|n| !matches!(n.status, NatStatus::Unused | NatStatus::Visitor) && n.passwd_hash.is_empty())
        .collect();
    if open.is_empty() {
        return Ok(());
    }
    if config.server.allow_no_password {
        warn!(countries = ?open.iter().map(|n| n.cnum).collect::<Vec<_>>(),
              "allow_no_password is on: anyone can log in as these countries");
        return Ok(());
    }
    if open.iter().any(|n| n.cnum == 0) {
        // docker-compose passes an unset variable on as an empty one.
        if let Some(password) = std::env::var("EMPIRE_DEITY_PASSWORD").ok().filter(|p| !p.is_empty()) {
            if let Some(problem) = nations::passwd_problem(&password) {
                anyhow::bail!("EMPIRE_DEITY_PASSWORD can't be used: {problem}");
            }
            nations::set_passwd(db, 0, &password).await?;
            info!("Deity password set from EMPIRE_DEITY_PASSWORD");
        } else {
            let password = subs::nat_util::random_passwd();
            let path = config.server.data_dir.join("deity-password");
            write_secret(&path, &password)?;
            nations::set_passwd(db, 0, &password).await?;
            info!(path = %path.display(), "Deity password generated; read it from this file, then delete the file");
        }
    }
    let players: Vec<u8> = open.iter().map(|n| n.cnum).filter(|c| *c != 0).collect();
    if !players.is_empty() {
        warn!(countries = ?players,
              "These countries have no password, so nobody can log in as them; \
               as deity, use: change password <new-password> <country>");
    }
    Ok(())
}

/// Write a file only the server's own user can read.
fn write_secret(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path); // an old file would keep its permissions
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    writeln!(options.open(path)?, "{text}")
}
