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

// Shared sector-spec parsing used by threshold, deliver, distribute, and other
// commands that accept a sector specifier argument.
//
// SPEC SYNTAX
//   *               — all owned sectors
//   X,Y             — exact sector (relative coords)
//   X,Y:R           — within radius R of X,Y (relative coords)
//   #N              — realm N (looks up bounding box from DB)
//
// CONDITION SUFFIX  (after a '?'; a space before the '?' is allowed)
//   ?FIELD OP VALUE[&FIELD OP VALUE...]   as in 4.4.1
//     OP is < > = or # (not equal); <=, >= and != also work.
//     FIELD is a commodity (civil, milit, food, iron, ...) or a sector
//     field (des, newdes, effic, mobil, work, avail, own, oldown, loyal,
//     min, gold, fert, ocontent, uran, che, mines, road, rail, dfense,
//     elev, fallout, terr, coastal, off); any unique prefix works.
//     VALUE is a number, another FIELD, or for des/newdes a letter.
//   e.g. ?des=m      iron mines only
//        ?civ<1000   sectors with fewer than 1000 civilians
//        ?des=a&eff<100
//
// Combined examples:
//   #1?des=m        — realm #1 iron mines
//   *?des=h         — all harbors
//   0,0:5?des=f     — food sectors within 5 of origin

use empire_db::nations;
use empire_types::commodity::Item;
use empire_types::sector::Sector;
use empire_types::coords::Coord;
use super::ctx::CmdCtx;
use crate::subs::geo;

/// A resolved sector selector.  Build with `SectSpec::parse`.
pub struct SectSpec {
    kind: SectSpecKind,
    /// Conditions from the ?... suffix; all must hold.
    conds: Vec<Cond>,
}

enum SectSpecKind {
    All,
    XY(Coord, Coord),
    Radius { cx: Coord, cy: Coord, dist: i32 },
    RealmBox { xl: Coord, xh: Coord, yl: Coord, yh: Coord },
}

impl SectSpec {
    /// Parse and resolve a sector spec string.
    /// Realm specs (`#N`) require a DB lookup; pass `ctx` for that.
    pub async fn parse(raw: &str, ctx: &CmdCtx<'_>) -> Result<Self, String> {
        // Allow "* ?civ<1000" as well as "*?civ<1000".
        let joined = join_cond(raw);
        let raw = joined.as_str();
        // Split on '?' to separate spec from condition
        let (spec_part, cond_part) = match raw.split_once('?') {
            Some((s, c)) => (s, Some(c)),
            None => (raw, None),
        };

        // Parse condition suffix
        let conds = parse_conds(cond_part)?;

        // Parse spec part
        let kind = if spec_part.is_empty() || spec_part == "*" {
            SectSpecKind::All

        } else if let Some(realm_str) = spec_part.strip_prefix('#') {
            // #N — realm bounding box
            let n: u16 = realm_str.trim().parse().ok().filter(|n| *n < 50)
                .ok_or_else(|| format!("Bad realm number: #{realm_str}"))?;
            let realms = nations::get_realms(ctx.db, ctx.cnum).await
                .map_err(|e| format!("DB error: {e}"))?;
            let r = realms.into_iter().find(|r| r.realm == n)
                .unwrap_or_else(|| super::realm::default_realm(ctx, n));
            SectSpecKind::RealmBox { xl: r.xl, xh: r.xh, yl: r.yl, yh: r.yh }

        } else if let Some((xl, xh, yl, yh)) = parse_rect(spec_part) {
            // XL:XH,YL:YH or XL:XH,Y — rectangle (relative coords)
            SectSpecKind::RealmBox {
                xl: ctx.x_abs(xl), xh: ctx.x_abs(xh),
                yl: ctx.y_abs(yl), yh: ctx.y_abs(yh),
            }

        } else if spec_part.contains(':') {
            // X,Y:R or @X,Y:R — radius
            let spec_part = spec_part.strip_prefix('@').unwrap_or(spec_part);
            let pos = spec_part.find(':').unwrap_or(spec_part.len());
            let (coord_part, dist_str) = spec_part.split_at(pos);
            let dist: i32 = dist_str[1..].trim().parse()
                .map_err(|_| format!("Bad radius in spec: {spec_part}"))?;
            let (rx, ry) = parse_rel_xy(coord_part)
                .ok_or_else(|| format!("Bad coordinates: {coord_part}"))?;
            SectSpecKind::Radius {
                cx: ctx.x_abs(rx),
                cy: ctx.y_abs(ry),
                dist,
            }

        } else if let Some((rx, ry)) = parse_rel_xy(spec_part) {
            // X,Y — exact
            SectSpecKind::XY(ctx.x_abs(rx), ctx.y_abs(ry))

        } else {
            return Err(format!("Unknown sector spec: {spec_part}"));
        };

        Ok(SectSpec { kind, conds })
    }

    /// Return true if sector `s` matches this spec.
    pub fn matches(&self, s: &Sector, world_x: i32, world_y: i32) -> bool {
        let pos_ok = match &self.kind {
            SectSpecKind::All => true,
            SectSpecKind::XY(x, y) => s.x == *x && s.y == *y,
            SectSpecKind::Radius { cx, cy, dist } => {
                geo::map_dist(s.x, s.y, *cx, *cy, world_x, world_y) <= *dist
            }
            SectSpecKind::RealmBox { xl, xh, yl, yh } => {
                in_range_wrap(s.x, *xl, *xh, world_x as i16)
                    && in_range_wrap(s.y, *yl, *yh, world_y as i16)
            }
        };
        if !pos_ok { return false; }
        self.conds.iter().all(|c| c.holds(s))
    }
}

/// Check if `v` is in the range [lo..=hi] with wrap-around at `wrap`.
/// `pub(crate)`: also used by plane_cmd.rs/ship_cmd.rs/land_cmd.rs for
/// their own `?realm=N` filter (unit specs already use `#N` to mean
/// "uid N" -- see plane_spec_matches et al -- so realm filtering for
/// units is spelled `?realm=N` instead, to avoid `#N` meaning two
/// different things depending on which command it's typed into).
pub(crate) fn in_range_wrap(v: i16, lo: i16, hi: i16, wrap: i16) -> bool {
    if hi >= lo {
        v >= lo && v <= hi
    } else {
        // Wrapped range: lo..wrap + 0..hi
        v >= lo || v <= hi
    }
}

/// Split a unit spec into its base (uid/range/list/wildcard/letter) part
/// and a `?key=value&key2=value2` condition suffix, used by
/// plane_cmd.rs/ship_cmd.rs/land_cmd.rs for `?realm=N` and `?type=X`.
pub(crate) fn parse_unit_filters(spec: &str) -> (&str, Vec<(&str, &str)>) {
    match spec.split_once('?') {
        Some((base, cond)) => {
            let filters = cond.split('&')
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.trim(), v.trim()))
                .collect();
            (base, filters)
        }
        None => (spec, Vec::new()),
    }
}

/// Look up a realm by number from a parsed filter list, if a `realm=N`
/// filter is present. Returns `Ok(None)` if there's no realm filter,
/// `Err` if `realm=N` was given but isn't a valid/set realm number.
pub(crate) async fn resolve_realm_filter(
    filters: &[(&str, &str)], ctx: &CmdCtx<'_>,
) -> Result<Option<empire_types::nation::Realm>, String> {
    let Some((_, v)) = filters.iter().find(|(k, _)| *k == "realm") else {
        return Ok(None);
    };
    let n: u16 = v.parse().map_err(|_| format!("Bad realm number: realm={v}"))?;
    let realms = empire_db::nations::get_realms(ctx.db, ctx.cnum).await
        .map_err(|e| format!("DB error: {e}"))?;
    Ok(Some(realms.into_iter().find(|r| r.realm == n)
        .unwrap_or_else(|| super::realm::default_realm(ctx, n))))
}

/// Parse a rectangle "XL:XH,YL:YH" or "XL:XH,Y" (relative coords).  The
/// x part must hold the ':', so "X,Y:R" stays a radius.
fn parse_rect(spec: &str) -> Option<(Coord, Coord, Coord, Coord)> {
    let (xs, ys) = spec.split_once(',')?;
    let (xl, xh) = xs.split_once(':')?;
    let (xl, xh): (Coord, Coord) = (xl.trim().parse().ok()?, xh.trim().parse().ok()?);
    let (yl, yh): (Coord, Coord) = match ys.split_once(':') {
        Some((a, b)) => (a.trim().parse().ok()?, b.trim().parse().ok()?),
        None => { let y = ys.trim().parse().ok()?; (y, y) }
    };
    Some((xl, xh, yl, yh))
}

/// Remove whitespace around the '?' and '&' of a condition, so that
/// "* ?civ < 1000" reads as "*?civ<1000".
fn join_cond(raw: &str) -> String {
    let raw = raw.trim();
    match raw.find('?') {
        Some(i) => {
            let cond: String = raw[i..].chars().filter(|c| !c.is_whitespace()).collect();
            format!("{}{}", raw[..i].trim_end(), cond)
        }
        None => raw.to_string(),
    }
}

/// A sector field a condition can test.  ref: sect_ca[] in nsc.c
#[derive(Clone, Copy, Debug, PartialEq)]
enum Field {
    Item(Item),
    Des, NewDes, Effic, Mobil, Off, Loyal, Terr, Avail, Elev, Work,
    Coastal, Min, Gold, Fert, OContent, Uran, Own, OldOwn, Mines,
    Che, Fallout, Road, Rail, Dfense,
}

/// Selector names, as 4.4.1 spells them.  Items first, then fields.
const FIELD_NAMES: &[(&str, Field)] = &[
    ("civil", Field::Item(Item::Civil)), ("milit", Field::Item(Item::Milit)),
    ("shell", Field::Item(Item::Shell)), ("gun", Field::Item(Item::Gun)),
    ("petrol", Field::Item(Item::Petrol)), ("iron", Field::Item(Item::Iron)),
    ("dust", Field::Item(Item::Dust)), ("bar", Field::Item(Item::Bar)),
    ("food", Field::Item(Item::Food)), ("oil", Field::Item(Item::Oil)),
    ("lcm", Field::Item(Item::Lcm)), ("hcm", Field::Item(Item::Hcm)),
    ("uw", Field::Item(Item::Uw)), ("rad", Field::Item(Item::Rad)),
    ("des", Field::Des), ("newdes", Field::NewDes), ("effic", Field::Effic),
    ("mobil", Field::Mobil), ("off", Field::Off), ("loyal", Field::Loyal),
    ("terr", Field::Terr), ("avail", Field::Avail), ("elev", Field::Elev),
    ("work", Field::Work), ("coastal", Field::Coastal), ("min", Field::Min),
    ("gold", Field::Gold), ("fert", Field::Fert), ("ocontent", Field::OContent),
    ("uran", Field::Uran), ("owner", Field::Own), ("oldown", Field::OldOwn),
    ("mines", Field::Mines), ("che", Field::Che), ("fallout", Field::Fallout),
    ("road", Field::Road), ("rail", Field::Rail), ("dfense", Field::Dfense),
];

/// Look up a selector: an exact name wins, else a unique prefix.
fn field_by_name(name: &str) -> Result<Option<Field>, String> {
    let name = name.to_ascii_lowercase();
    if let Some((_, f)) = FIELD_NAMES.iter().find(|(n, _)| *n == name) {
        return Ok(Some(*f));
    }
    let hits: Vec<&(&str, Field)> =
        FIELD_NAMES.iter().filter(|(n, _)| n.starts_with(name.as_str())).collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(hits[0].1)),
        _ => Err(format!(
            "'{name}' is ambiguous: {}",
            hits.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
        )),
    }
}

impl Field {
    fn value(self, s: &Sector) -> i64 {
        match self {
            Field::Item(i) => s.items.get(i) as i64,
            Field::Des => s.sector_type.mnemonic() as i64,
            Field::NewDes => s.new_type.mnemonic() as i64,
            Field::Effic => s.effic as i64,
            Field::Mobil => s.mobil as i64,
            Field::Off => s.off as i64,
            Field::Loyal => s.loyal as i64,
            Field::Terr => s.terr[0] as i64,
            Field::Avail => s.avail as i64,
            Field::Elev => s.elev as i64,
            Field::Work => s.work as i64,
            Field::Coastal => s.coastal as i64,
            Field::Min => s.min as i64,
            Field::Gold => s.gmin as i64,
            Field::Fert => s.fertil as i64,
            Field::OContent => s.oil as i64,
            Field::Uran => s.uran as i64,
            Field::Own => s.own as i64,
            Field::OldOwn => s.old_own as i64,
            Field::Mines => s.mines as i64,
            Field::Che => s.che as i64,
            Field::Fallout => s.fallout as i64,
            Field::Road => s.road as i64,
            Field::Rail => s.rail as i64,
            Field::Dfense => s.defense as i64,
        }
    }

    fn is_des(self) -> bool {
        matches!(self, Field::Des | Field::NewDes)
    }
}

#[derive(Debug)]
enum Operand {
    Field(Field),
    Num(i64),
}

impl Operand {
    fn value(&self, s: &Sector) -> i64 {
        match self {
            Operand::Field(f) => f.value(s),
            Operand::Num(n) => *n,
        }
    }
}

#[derive(Debug)]
struct Cond {
    lhs: Operand,
    op: &'static str,
    rhs: Operand,
}

impl Cond {
    fn holds(&self, s: &Sector) -> bool {
        let (l, r) = (self.lhs.value(s), self.rhs.value(s));
        match self.op {
            "<" => l < r,
            ">" => l > r,
            "<=" => l <= r,
            ">=" => l >= r,
            "=" => l == r,
            _ => l != r, // "#" and "!="
        }
    }
}

/// Parse "civ<1000&des=a" into conditions.  ref: nstr_comp() in nstr.c
fn parse_conds(cond: Option<&str>) -> Result<Vec<Cond>, String> {
    let Some(cond) = cond else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for part in cond.split('&').filter(|p| !p.is_empty()) {
        let Some(i) = part.find(['<', '>', '=', '#', '!']) else {
            return Err(format!("'{part}' has no comparison (use <, >, = or #)"));
        };
        let rest = &part[i..];
        let op = ["<=", ">=", "!=", "<", ">", "=", "#"]
            .into_iter()
            .find(|o| rest.starts_with(o))
            .ok_or_else(|| format!("Bad comparison in '{part}'"))?;
        let (lname, rval) = (&part[..i], &rest[op.len()..]);
        let lhs = field_by_name(lname)?
            .ok_or_else(|| format!("'{lname}' is not a sector field or commodity"))?;
        let rhs = if let Ok(n) = rval.parse::<i64>() {
            Operand::Num(n)
        } else if lhs.is_des() && rval.chars().count() == 1 {
            Operand::Num(rval.chars().next().unwrap() as i64)
        } else if let Some(f) = field_by_name(rval)? {
            Operand::Field(f)
        } else {
            return Err(format!("Bad value '{rval}' in '{part}'"));
        };
        out.push(Cond { lhs: Operand::Field(lhs), op, rhs });
    }
    Ok(out)
}

/// Convenience synchronous helper for commands that don't need realm support.
/// Falls back to SectSpec::parse semantics but returns bool directly.
/// NOTE: does NOT support `#N` — use `SectSpec::parse` for full support.
pub fn matches_area(s: &Sector, spec: &str, ctx: &CmdCtx<'_>) -> bool {
    // Split condition
    let joined = join_cond(spec);
    let (spec_part, cond_part) = match joined.split_once('?') {
        Some((s, c)) => (s, Some(c)),
        None => (joined.as_str(), None),
    };
    let conds = parse_conds(cond_part).unwrap_or_default();

    let pos_ok = if spec_part.is_empty() || spec_part == "*" {
        true
    } else if let Some(pos) = spec_part.find(':') {
        let (coord_part, dist_str) = spec_part.split_at(pos);
        if let (Some((rx, ry)), Ok(dist)) =
            (parse_rel_xy(coord_part), dist_str[1..].trim().parse::<i32>())
        {
            let ax = ctx.x_abs(rx);
            let ay = ctx.y_abs(ry);
            geo::map_dist(s.x, s.y, ax, ay, ctx.world_x, ctx.world_y) <= dist
        } else {
            true
        }
    } else if let Some((rx, ry)) = parse_rel_xy(spec_part) {
        s.x == ctx.x_abs(rx) && s.y == ctx.y_abs(ry)
    } else {
        true
    };

    if !pos_ok { return false; }
    conds.iter().all(|c| c.holds(s))
}

/// Parse "X,Y" relative coordinate string.
pub fn parse_rel_xy(s: &str) -> Option<(i16, i16)> {
    let (xs, ys) = s.split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

#[cfg(test)]
mod cond_tests {
    use super::*;
    use empire_types::commodity::Inventory;
    use empire_types::sector::{DistEntry, SectorType};

    fn sect(t: SectorType, civ: i16, eff: i8) -> Sector {
        let mut s = Sector { seqno: Default::default(),
            uid: 0, own: 6, x: 0, y: 0, sector_type: t, effic: eff, mobil: 40,
            off: false, loyal: 0, terr: [0; 4], dterr: 0, dist_x: 0, dist_y: 0,
            avail: 0, flags: 0, elev: 0, work: 100, coastal: false, new_type: t,
            min: 0, gmin: 0, fertil: 0, oil: 0, uran: 0, old_own: 6, che: 0,
            che_target: 0, road: 0, rail: 0, defense: 0, items: Inventory::zero(),
            del: [DistEntry::default(); 26], mines: 0, pstage: 0, ptime: 0, fallout: 0,
        };
        s.items.set(Item::Civil, civ);
        s
    }

    fn all(cond: &str, s: &Sector) -> bool {
        parse_conds(Some(cond)).unwrap().iter().all(|c| c.holds(s))
    }

    #[test]
    fn item_and_field_conditions() {
        let a = sect(SectorType::Agri, 600, 100);
        let c = sect(SectorType::Capital, 1000, 100);
        assert!(all("civ<1000", &a));
        assert!(!all("civ<1000", &c));
        assert!(all("civil#600", &c));
        assert!(all("civ>=1000", &c));
        assert!(all("des=a&eff=100", &a));
        assert!(!all("des=a&civ>600", &a));
        assert!(all("des#a", &c));
        assert!(all("mil<civ", &a));
        assert!(all("mob>0", &a));
    }

    #[test]
    fn bad_conditions_are_errors() {
        assert!(parse_conds(Some("bogus<3")).is_err());
        assert!(parse_conds(Some("civ")).is_err());
        assert!(parse_conds(Some("o<3")).is_err()); // ambiguous
    }

    #[test]
    fn space_before_condition() {
        assert_eq!(join_cond("* ?civ < 1000"), "*?civ<1000");
        assert_eq!(join_cond("#0?civ<1000"), "#0?civ<1000");
        assert_eq!(join_cond("3,4"), "3,4");
    }

    #[test]
    fn rectangle_specs() {
        assert_eq!(parse_rect("-3:3,-2:2"), Some((-3, 3, -2, 2)));
        assert_eq!(parse_rect("-3:3,4"), Some((-3, 3, 4, 4)));
        assert_eq!(parse_rect("0,0:5"), None); // radius, not a rectangle
        assert_eq!(parse_rect("3,4"), None);
    }
}
