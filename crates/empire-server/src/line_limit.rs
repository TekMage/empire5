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
// New in empire-platform; 4.4.1 has fixed-size line buffers instead.

//! Cuts off a client that sends an endless line.
//!
//! `Lines` collects a line in memory until its newline arrives, so a client
//! that never sends one could use up the server's memory, even before
//! logging in.

use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, ReadBuf};

/// Longest line read, in bytes.  Longer than protocol::MAX_LINE, so a line
/// that is only a little too long still gets a polite answer.
const MAX_READ: usize = 16 * 1024;

pub struct LineLimit<R> {
    inner: R,
    /// Bytes read since the last newline.
    run: usize,
}

impl<R> LineLimit<R> {
    pub fn new(inner: R) -> Self {
        LineLimit { inner, run: 0 }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LineLimit<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>)
        -> Poll<io::Result<()>>
    {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        for &b in &buf.filled()[before..] {
            self.run = if b == b'\n' { 0 } else { self.run + 1 };
            if self.run > MAX_READ {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, "line too long")));
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn many_ordinary_lines_pass() {
        let text = "0123456789\n".repeat(10_000);
        let mut lines = BufReader::new(LineLimit::new(text.as_bytes())).lines();
        let mut n = 0;
        while lines.next_line().await.unwrap().is_some() { n += 1; }
        assert_eq!(n, 10_000);
    }

    #[tokio::test]
    async fn an_endless_line_is_cut_off() {
        let mut lines = BufReader::new(LineLimit::new(tokio::io::repeat(b'x'))).lines();
        assert!(lines.next_line().await.is_err());
    }
}
