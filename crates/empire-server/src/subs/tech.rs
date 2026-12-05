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
// Ported from: src/lib/global/misc.c (techfact())

// Shared tech-scaling helper. Mirrors 4.4.1's `techfact(tech, base)`, already
// duplicated inline in a couple of places (e.g. radar_cmd.rs); promoted here
// so the new gunnery/torpedo code (which needs it three times) has one home.

/// Scale `base` by tech level. tech=0 gives base/4; higher tech
/// asymptotically approaches (but never reaches) `base` itself.
pub fn techfact(base: f64, tech: f64) -> f64 {
    base * (50.0 + tech) / (200.0 + tech)
}

/// `effrange()` in landgun.c: gun range for range factor `rng` at `tech`
/// (tech truncated to an integer, as the reference does).
pub fn effrange(rng: f64, tech: f64) -> f64 {
    techfact(rng / 2.0, tech.trunc())
}

/// `SHP_RNG`/`LND_FRG`: a hull or unit built above its type's base tech
/// gets `base * log35(tech_above)` (never less than `base`), truncated to an
/// integer like `m_frnge()`/`l_frg()`.
pub fn tech_scaled_range(base: i32, tech_above: i32) -> i32 {
    if tech_above <= 0 { return base; }
    let f = (tech_above as f64).ln() / 35f64.ln();
    (base as f64 * f.max(1.0)) as i32
}

/// `roundrange()`/`roundavg()`: round a fractional range up with
/// probability equal to its fraction, so a 2.3 range reaches 3 sectors
/// 30% of the time.
pub fn roundrange(r: f64, rng: &mut impl rand::Rng) -> i32 {
    if r < 0.0 { return -1; }
    let flr = r.floor();
    flr as i32 + i32::from(rng.gen::<f64>() < r - flr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    #[test]
    fn roundrange_rounds_up_by_fraction() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        assert_eq!(roundrange(2.0, &mut rng), 2);
        let ups = (0..10_000).filter(|_| roundrange(1.25, &mut rng) == 2).count();
        assert!((2_000..3_000).contains(&ups), "{ups}");
        assert_eq!(roundrange(-1.0, &mut rng), -1);
    }

    #[test]
    fn tech_scaled_range_never_below_base() {
        assert_eq!(tech_scaled_range(4, 0), 4);
        assert_eq!(tech_scaled_range(4, 10), 4);   // log35(10) < 1
        assert_eq!(tech_scaled_range(4, 35 * 35), 8);
    }

    #[test]
    fn techfact_at_zero_tech() {
        assert_eq!(techfact(10.0, 0.0), 2.5);
    }

    #[test]
    fn techfact_at_high_tech() {
        assert_eq!(techfact(10.0, 100.0), 5.0);
    }

    #[test]
    fn techfact_asymptotes_toward_base() {
        let high = techfact(10.0, 1_000_000.0);
        assert!(high > 9.9 && high < 10.0);
    }
}
