// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 2024-2026, Dave Nye
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.

//! Keep everything sent to a client 7-bit ASCII.
//!
//! The Empire client protocol is ASCII.  The 4.4.1 C client treats a byte
//! with the high bit set as "show this character in standout" and strips
//! the bit, so a UTF-8 em dash (E2 80 94) shows up as a highlighted `b`
//! followed by two invisible control characters.  Server strings and info
//! pages contain such characters (em dashes, box drawing, arrows), and so
//! may anything a player types.  [`AsciiWriter`] wraps the socket and
//! replaces them with ASCII look-alikes, so no code path can leak them.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;

/// ASCII stand-in for a non-ASCII character.
fn replacement(c: char) -> &'static str {
    match c {
        // dashes, minus signs and horizontal box-drawing lines
        '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{2500}' | '\u{2501}'
        | '\u{2504}' | '\u{2505}' | '\u{2508}' | '\u{2509}' | '\u{2550}' => "-",
        // vertical box-drawing lines
        '\u{2502}' | '\u{2503}' | '\u{2551}' => "|",
        // box-drawing corners and junctions
        '\u{250C}'..='\u{254B}' | '\u{2552}'..='\u{256C}' => "+",
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{2032}' => "'",
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{2033}' => "\"",
        '\u{2026}' => "...",
        '\u{2022}' | '\u{00B7}' | '\u{2219}' => "*",
        '\u{00D7}' => "x",
        '\u{2192}' | '\u{21D2}' => "->",
        '\u{2190}' | '\u{21D0}' => "<-",
        '\u{2194}' | '\u{21D4}' => "<->",
        '\u{2265}' => ">=",
        '\u{2264}' => "<=",
        '\u{2260}' => "!=",
        '\u{00A0}' | '\u{2002}'..='\u{200A}' => " ",
        '\u{00B0}' => " deg",
        '\u{00B1}' => "+/-",
        _ => "?",
    }
}

/// Convert `bytes` to 7-bit ASCII.  Invalid UTF-8 becomes `?`.
pub fn to_ascii(bytes: &[u8]) -> Vec<u8> {
    if bytes.is_ascii() {
        return bytes.to_vec();
    }
    let text = String::from_utf8_lossy(bytes);
    let mut out = Vec::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c as u8);
        } else {
            out.extend_from_slice(replacement(c).as_bytes());
        }
    }
    out
}

/// An `AsyncWrite` that converts everything written through it to ASCII.
///
/// Each `poll_write` converts the whole buffer and does not report it
/// written until the converted bytes have all reached the inner writer.
/// While it returns `Pending`, the caller (`write_all`) calls again with
/// the same buffer, so the stashed conversion is simply drained further.
pub struct AsciiWriter<W> {
    inner: W,
    /// Converted bytes not yet accepted by `inner`.
    pending: Vec<u8>,
    /// How far into `pending` has been written.
    done: usize,
    /// Length of the caller's buffer that `pending` came from.
    src_len: usize,
}

impl<W> AsciiWriter<W> {
    pub fn new(inner: W) -> Self {
        AsciiWriter { inner, pending: Vec::new(), done: 0, src_len: 0 }
    }
}

impl<W: AsyncWrite + Unpin> AsciiWriter<W> {
    /// Push `pending` into the inner writer until it is all accepted.
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.done < self.pending.len() {
            let n = match Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.done..]) {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            };
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.done += n;
        }
        self.pending.clear();
        self.done = 0;
        Poll::Ready(Ok(()))
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for AsciiWriter<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.pending.is_empty() {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            this.pending = to_ascii(buf);
            this.done = 0;
            this.src_len = buf.len();
        }
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Poll::Ready(Ok(this.src_len)),
            Poll::Ready(Err(e)) => {
                this.pending.clear();
                this.done = 0;
                Poll::Ready(Err(e))
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn em_dash_becomes_hyphen() {
        assert_eq!(
            to_ascii("1 BUDGET PREVIEW — next update\n".as_bytes()),
            b"1 BUDGET PREVIEW - next update\n"
        );
    }

    #[test]
    fn common_symbols() {
        assert_eq!(to_ascii("100→50 civs, need ≥2%, 3×4".as_bytes()), b"100->50 civs, need >=2%, 3x4");
        assert_eq!(to_ascii("┌──┬──┐\n│a │b │".as_bytes()), b"+--+--+\n|a |b |");
        assert_eq!(to_ascii("• one … two".as_bytes()), b"* one ... two");
    }

    #[test]
    fn ascii_passes_through_and_unknown_is_question_mark() {
        assert_eq!(to_ascii(b"6 [0:640] Command : "), b"6 [0:640] Command : ");
        assert_eq!(to_ascii("caf\u{e9} \u{1F600}".as_bytes()), b"caf? ?");
        assert_eq!(to_ascii(&[b'a', 0xFF, b'b']), b"a?b");
    }

    #[tokio::test]
    async fn writer_output_is_ascii() {
        let mut w = AsciiWriter::new(Vec::new());
        w.write_all("1 22 sectors — insufficient workforce\n".as_bytes()).await.unwrap();
        w.write_all(b"6 [0:640] Command : ").await.unwrap();
        w.flush().await.unwrap();
        assert_eq!(w.inner, b"1 22 sectors - insufficient workforce\n6 [0:640] Command : ".to_vec());
        assert!(w.inner.is_ascii());
    }
}
