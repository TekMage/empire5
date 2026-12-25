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
// Ported from: the seqno field of struct emptypedstr (include/file.h)
// and get_seqno()/new_seqno() in src/lib/common/file.c

//! Record version numbers.
//!
//! Every sector, ship, plane and land unit carries the version it had in
//! the database when it was read.  Each save bumps the stored version, so
//! a save from a copy older than the database (a "stale write") is caught
//! instead of silently erasing what happened in between.
//!
//! The counter sits in an atomic so that `put(&record)` can record the new
//! version on the caller's copy without needing `&mut`: a record saved
//! twice in a row by the same command stays current.  A clone keeps the
//! version of the copy it was taken from.

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Version of a stored record.  0 means "never read from the database"
/// (a brand-new record).
#[derive(Default)]
pub struct Seqno(AtomicU32);

impl Seqno {
    pub fn new(v: u32) -> Self {
        Seqno(AtomicU32::new(v))
    }

    pub fn get(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, v: u32) {
        self.0.store(v, Ordering::Relaxed)
    }
}

impl Clone for Seqno {
    fn clone(&self) -> Self {
        Seqno::new(self.get())
    }
}

impl fmt::Debug for Seqno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.get())
    }
}

impl PartialEq for Seqno {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}

impl Eq for Seqno {}

impl Serialize for Seqno {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u32(self.get())
    }
}

impl<'de> Deserialize<'de> for Seqno {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Seqno::new(u32::deserialize(d)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_keeps_version_and_set_is_visible() {
        let a = Seqno::new(3);
        let b = a.clone();
        a.set(4);
        assert_eq!(a.get(), 4);
        assert_eq!(b.get(), 3);
        assert_eq!(Seqno::default().get(), 0);
    }
}
