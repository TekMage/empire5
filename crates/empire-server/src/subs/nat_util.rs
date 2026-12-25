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
// Ported from: src/lib/subs/natsub.c, src/lib/subs/natarg.c
// Known contributors to the original:
//    Markus Armbruster, 2009-2013
//    Ron Koenderink, 2008-2009

// Nation display and validation utilities.

use empire_types::nation::Nation;
use empire_types::coords::NatId;

// ── Nation display ────────────────────────────────────────────────────────────

/// Format a nation as "CountryName (#N)".
/// Equivalent to C's `prnat(np)`.
pub fn format_nat(nat: &Nation) -> String {
    format!("{} (#{})", nat.name, nat.cnum)
}

/// Format a nation by ID, falling back to "#N" if not found.
/// Equivalent to C's `prnatid(cnum)`.
pub fn format_nat_id(cnum: NatId, nations: &[Nation]) -> String {
    match nations.iter().find(|n| n.cnum == cnum) {
        Some(nat) => format_nat(nat),
        None      => format!("#{cnum}"),
    }
}

// ── Nation name validation ────────────────────────────────────────────────────

/// Validate a proposed country name.
/// Returns `Ok(())` if the name is valid and unique (ignoring `cnum`'s own entry).
/// Returns `Err(message)` with a player-facing error.
///
/// Rules (from C's `check_nat_name`):
///   - Must be non-empty and not all whitespace.
///   - No control characters.
///   - Length ≤ 19 characters (C used fixed char[20]).
///   - Must not duplicate any other nation's name.
///
/// Equivalent to C's `check_nat_name(cname, cnum)`.
pub fn check_nat_name(
    name: &str,
    cnum: NatId,
    existing: &[Nation],
) -> Result<(), String> {
    if name.len() > 19 {
        return Err("Country name too long".to_string());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("No control characters allowed in country names!".to_string());
    }
    if name.trim().is_empty() {
        return Err("Country name can't be all blank".to_string());
    }
    for n in existing {
        if n.cnum != cnum && n.name == name {
            return Err(format!("Country #{} is already called `{name}`", n.cnum));
        }
    }
    Ok(())
}

/// Parse a nation argument (number or prefix match of country name).
/// Returns the matching nation, or an error message.
///
/// If `arg` is purely numeric, treat as country number.
/// Otherwise, find nations whose names start with `arg` (case-sensitive).
/// Equivalent to the logic behind C's `natargp()` / `cnumb()`.
pub fn parse_nat_arg<'a>(arg: &str, nations: &'a [Nation]) -> Result<&'a Nation, String> {
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        return Err("No country specified".to_string());
    }

    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let n: u8 = trimmed.parse()
            .map_err(|_| format!("Invalid country number: {trimmed}"))?;
        return nations.iter().find(|nat| nat.cnum == n)
            .ok_or_else(|| format!("Country '{trimmed}' doesn't exist."));
    }

    let matches: Vec<_> = nations.iter()
        .filter(|n| n.name.starts_with(trimmed))
        .collect();

    match matches.len() {
        0 => Err(format!("Country '{trimmed}' doesn't exist.")),
        1 => Ok(matches[0]),
        _ => Err(format!("Country '{trimmed}' is ambiguous")),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

/// Longest country or representative name.  ref: nat_cnam in nat.h
pub const MAX_NAME_LEN: usize = 19;

/// Why `name` can't be a country or representative name, or None if it is
/// fine.  Stricter than check_nat_name() in natsub.c: plain ASCII, because
/// reports cut names to a column width, and no spaces, because the login
/// protocol splits its lines at them.
pub fn name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("Name cannot be blank".to_string());
    }
    if name.len() > MAX_NAME_LEN {
        return Some(format!("Name too long (max {MAX_NAME_LEN} characters)"));
    }
    if !name.bytes().all(|b| b.is_ascii_graphic()) {
        return Some("Use only letters, digits and punctuation, no spaces".to_string());
    }
    None
}

/// A random password: about 69 bits, without look-alikes such as 0/O.
pub fn random_passwd() -> String {
    use rand::Rng;
    const SET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";
    let mut rng = rand::rngs::OsRng;
    (0..14).map(|_| SET[rng.gen_range(0..SET.len())] as char).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use empire_types::nation::{Nation, NatStatus, NatFlags};

    pub(crate) fn make_nation(cnum: u8, name: &str) -> Nation {
        Nation {
            uid: cnum as i32, cnum, status: NatStatus::Active,
            flags: NatFlags::empty(),
            name: name.to_string(), representative: String::new(),
            host_addr: String::new(), user_id: String::new(),
            xcap: 0, ycap: 0, xorg: 0, yorg: 0,
            money: 0, reserve: 0,
            tech: 0.0, research: 0.0, education: 0.0, happiness: 0.0,
            login_count: 0, tele_cnt: 0,
            passwd_hash: String::new(), last_login: 0, last_logout: 0,
            ann_cnt: 0, last_ann_read: 0, news_time: 0,
            btu: 640, btu_tick: 0, timeused: 0,
        }
    }

    #[test]
    fn format_nat_output() {
        let n = make_nation(3, "Freedonia");
        assert_eq!(format_nat(&n), "Freedonia (#3)");
    }

    #[test]
    fn check_nat_name_ok() {
        let nations = vec![make_nation(1, "Existing")];
        assert!(check_nat_name("NewName", 2, &nations).is_ok());
    }

    #[test]
    fn check_nat_name_duplicate() {
        let nations = vec![make_nation(1, "Existing")];
        let err = check_nat_name("Existing", 2, &nations).unwrap_err();
        assert!(err.contains("already called"));
    }

    #[test]
    fn check_nat_name_same_cnum_ok() {
        // Renaming your own country to the same name is OK
        let nations = vec![make_nation(1, "Existing")];
        assert!(check_nat_name("Existing", 1, &nations).is_ok());
    }

    #[test]
    fn check_nat_name_blank() {
        let err = check_nat_name("   ", 1, &[]).unwrap_err();
        assert!(err.contains("blank"));
    }

    #[test]
    fn parse_nat_arg_by_number() {
        let nations = vec![make_nation(2, "Freedonia")];
        let n = parse_nat_arg("2", &nations).unwrap();
        assert_eq!(n.cnum, 2);
    }

    #[test]
    fn parse_nat_arg_by_prefix() {
        let nations = vec![make_nation(2, "Freedonia"), make_nation(3, "Graustark")];
        let n = parse_nat_arg("Free", &nations).unwrap();
        assert_eq!(n.cnum, 2);
    }

    #[test]
    fn parse_nat_arg_ambiguous() {
        let nations = vec![make_nation(2, "Freedonia"), make_nation(3, "Freedom")];
        assert!(parse_nat_arg("Free", &nations).is_err());
    }

    #[test]
    fn names_must_be_plain_and_short() {
        for ok in ["1", "EvilEmpire", "New_York", "a-b.c"] {
            assert!(name_problem(ok).is_none(), "{ok}");
        }
        for bad in ["", "two words", "caf\u{e9}", "tab\there", "12345678901234567890"] {
            assert!(name_problem(bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn random_passwords_are_usable_and_differ() {
        let (a, b) = (random_passwd(), random_passwd());
        assert_ne!(a, b);
        assert!(empire_db::nations::passwd_problem(&a).is_none());
    }
}
