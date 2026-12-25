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

// Shared game state and session registry.
//
// GameState is held behind Arc<RwLock<GameState>>:
//   - Update engine acquires a write lock for the full tick duration.
//   - Player command handlers acquire a read lock (concurrent OK).
//
// SessionRegistry is a separate Arc<SessionRegistry> with its own Mutex so
// that login/logout bookkeeping never blocks on the update-engine write lock.
// Mirrors the Players queue (accept.c) and getplayer() (accept.c).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use empire_db::Db;

// ── Game state (behind Arc<RwLock>) ──────────────────────────────────────────

pub struct GameState {
    pub db: Db,
    /// Monotonically increasing update counter (ETU tick number).
    pub update_number: u64,
    /// When false, the update loop skips ticks (set by disable/enable commands).
    pub updates_enabled: Arc<AtomicBool>,
    /// AbortHandle for a pending scheduled shutdown task (None when no shutdown pending).
    pub shutdown_handle: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    /// Signal the update loop to fire immediately (used by the `force` command).
    pub force_update: Arc<tokio::sync::Notify>,
    /// Unix timestamp (seconds) when the next update is scheduled; 0 = unknown.
    pub next_update_at: Arc<AtomicU64>,
    /// One command at a time, server-wide.  A command reads records,
    /// changes them and writes them back; two players' commands running
    /// interleaved would erase each other's changes (a bot's `deliver`
    /// once undid a paradrop's capture).  4.4.1 gets the same guarantee
    /// from its non-preemptive threads.  Take it after the `state` read
    /// lock, never before, or a waiting update can deadlock the queue.
    pub cmd_lock: Arc<tokio::sync::Mutex<()>>,
}

impl GameState {
    pub fn new(db: Db) -> Self {
        GameState {
            db,
            update_number: 0,
            updates_enabled: Arc::new(AtomicBool::new(true)),
            shutdown_handle: Arc::new(Mutex::new(None)),
            force_update: Arc::new(tokio::sync::Notify::new()),
            next_update_at: Arc::new(AtomicU64::new(0)),
            cmd_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

// ── Session registry (separate Arc<SessionRegistry>) ─────────────────────────

/// Metadata about one active player session.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub cnum: u8,
    pub host_addr: String,
    pub user_id: String,
    /// Formatted as "Session-{N}" for the journal thread column.
    pub thread_name: String,
}

/// Tracks which country numbers have an active PS_PLAYING session.
/// Mirrors the Players linked-list and getplayer() in src/lib/player/accept.c.
pub struct SessionRegistry {
    inner: Mutex<HashMap<u8, SessionInfo>>,
}

impl SessionRegistry {
    pub fn new() -> Self {
        SessionRegistry { inner: Mutex::new(HashMap::new()) }
    }

    /// Attempt to register a new session for `cnum`.
    /// Returns `false` (country in use) if a session for that cnum already exists.
    pub fn try_enter(&self, info: SessionInfo) -> bool {
        let mut map = self.inner.lock().unwrap();
        if map.contains_key(&info.cnum) {
            return false;
        }
        map.insert(info.cnum, info);
        true
    }

    /// Remove the session for `cnum` (called on disconnect).
    pub fn leave(&self, cnum: u8) {
        self.inner.lock().unwrap().remove(&cnum);
    }

    /// Remove the session for `cnum` if it is still the one `thread_name`
    /// registered.  After a `kill` the country may belong to a new session.
    pub fn leave_own(&self, cnum: u8, thread_name: &str) {
        let mut map = self.inner.lock().unwrap();
        if map.get(&cnum).is_some_and(|s| s.thread_name == thread_name) {
            map.remove(&cnum);
        }
    }

    /// Is `thread_name` still the session playing `cnum`?
    pub fn is_playing(&self, cnum: u8, thread_name: &str) -> bool {
        self.inner.lock().unwrap().get(&cnum).is_some_and(|s| s.thread_name == thread_name)
    }

    /// Return a copy of the SessionInfo for `cnum` if it is currently playing.
    pub fn get(&self, cnum: u8) -> Option<SessionInfo> {
        self.inner.lock().unwrap().get(&cnum).cloned()
    }

    /// Return the number of currently active sessions.
    pub fn count(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn info(cnum: u8, thread: &str) -> SessionInfo {
        SessionInfo { cnum, host_addr: String::new(), user_id: String::new(), thread_name: thread.into() }
    }

    #[test]
    fn a_killed_session_cannot_evict_its_successor() {
        let r = SessionRegistry::new();
        assert!(r.try_enter(info(1, "Session-1")));
        r.leave(1); // `kill` from another connection
        assert!(r.try_enter(info(1, "Session-2")));
        assert!(!r.is_playing(1, "Session-1"));
        r.leave_own(1, "Session-1"); // the old one winds down
        assert!(r.is_playing(1, "Session-2"));
        r.leave_own(1, "Session-2");
        assert_eq!(r.count(), 0);
    }
}
