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

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Db(#[from] empire_db::DbError),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("session closed")]
    SessionClosed,
    #[error("authentication failed")]
    AuthFailed,
    #[error("command error: {0}")]
    Command(String),
}

pub type ServerResult<T> = Result<T, ServerError>;

/// True when the client simply hung up: it closed or reset the connection
/// while the server was reading from or writing to it.
///
/// This is routine traffic, not a fault.  Players abandon a login prompt, port
/// scanners probe 6665, and the Docker healthcheck opens a socket purely to
/// confirm something is listening — each of which surfaces as an I/O error on
/// the session task.  Logging them as warnings buries real problems in noise
/// (the healthcheck alone fires twice a minute), so callers use this to drop
/// them to debug level instead.
pub fn is_hangup(err: &ServerError) -> bool {
    matches!(
        err,
        ServerError::Io(e) if matches!(
            e.kind(),
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    fn io_err(kind: ErrorKind) -> ServerError {
        ServerError::Io(Error::new(kind, "test"))
    }

    /// A client hanging up must not reach the warning stream.
    #[test]
    fn hangups_are_recognised() {
        for kind in [ErrorKind::ConnectionReset, ErrorKind::ConnectionAborted,
                     ErrorKind::BrokenPipe, ErrorKind::UnexpectedEof] {
            assert!(is_hangup(&io_err(kind)), "{kind:?} should count as a hangup");
        }
    }

    /// Real faults stay loud.
    #[test]
    fn real_errors_are_not_hangups() {
        assert!(!is_hangup(&io_err(ErrorKind::PermissionDenied)));
        assert!(!is_hangup(&io_err(ErrorKind::TimedOut)));
        assert!(!is_hangup(&ServerError::Protocol("bad line".into())));
        assert!(!is_hangup(&ServerError::SessionClosed));
    }
}
