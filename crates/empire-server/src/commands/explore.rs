// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 1986-2021, Dave Pare, Jeff Bailey, Thomas Ruschak,
//               Ken Stevens, Steve McClure, Markus Armbruster
// Copyright (C) 2024-2026, Dave Nye
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.
//
// Ported from: src/lib/commands/expl.c

// "explore" command — move civilians into adjacent wilderness to claim it.
//
// Usage: explore <x,y> <path> <commodity> <amount>
//   e.g. explore 0,0 j civ 10
//        explore 0,0 nnb food 50
//
// The player specifies a starting sector they own, a direction path (u=UR,
// j=R, n=DR, b=DL, g=L, y=UL, h=stop), a commodity type (civ, food, mil,
// etc.) and an amount.  The commodity is moved step by step along the path.
// Every unowned sector passed becomes the player's, and the explorers are
// shared out evenly among them (rest in the last one) -- an extension of
// 4.4.1, which claims only the end sector.  Never more sectors are claimed
// than there are explorers.  Only civs and mil explore, as in 4.4.1.
// Sea, wasteland, sanctuary and other countries' sectors cannot be
// entered; mountains can, at their (high) mobility cost.
//
// Mobility cost: each step costs the destination sector's terrain movement
// cost (Sector::mcost — scaled by its efficiency and discounted by any road
// built there, so highways/bridges at high efficiency are cheap or free).  The walk
// stops as soon as the source sector can't afford the next step, mirroring
// 4.4.1's move_ground() — mobility never goes negative.

use empire_db::sectors;
use empire_types::commodity::Item;
use empire_types::sector::{MobType, SectorType};
use crate::subs::geo;
use super::ctx::CmdCtx;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    // Parse: <x,y> <path> <comm> <amount>
    let parts: Vec<&str> = args.splitn(4, ' ').collect();
    if parts.len() < 4 {
        return "a Usage: explore <x,y> <path> <comm> <amount>\n".to_string();
    }
    let xy_str   = parts[0];
    let path_str = parts[1];
    let comm_str = parts[2].trim();
    let amt_str  = parts[3].trim();

    let (rel_x, rel_y) = match parse_xy(xy_str) {
        Some(v) => v,
        None => return format!("a Bad sector: {xy_str}\n"),
    };
    let abs_x = ctx.x_abs(rel_x);
    let abs_y = ctx.y_abs(rel_y);

    let item = match item_from_str(comm_str) {
        Some(i) => i,
        None => return format!("a Unknown commodity: {comm_str}\n"),
    };

    let amount: i16 = match amt_str.parse() {
        Ok(n) if n > 0 => n,
        _ => return format!("a Bad amount: {amt_str}\n"),
    };

    // Load starting sector — must be owned by this player
    let mut src = match sectors::get_at(ctx.db, abs_x, abs_y).await {
        Ok(Some(s)) => s,
        Ok(None)    => return format!("a Sector {rel_x},{rel_y} does not exist\n"),
        Err(e)      => return format!("a DB error: {e}\n"),
    };
    if src.own != ctx.cnum {
        return format!("a You don't own {rel_x},{rel_y}\n");
    }

    // Only people explore.  ref: explo()
    if item != Item::Civil && item != Item::Milit {
        return "a You can only explore with civs and mil.\n".to_string();
    }
    if item == Item::Civil && src.old_own != src.own {
        return "a You can't explore with conquered populace!\n".to_string();
    }
    let have = src.items.get(item);
    if have <= 0 {
        return format!("a No {} in {rel_x},{rel_y}\n", item.name());
    }
    let mut out = String::new();
    let amount = if amount > have {
        out.push_str(&format!("1 Only exploring with {have}.\n"));
        have
    } else {
        amount
    };

    if src.mobil <= 0 {
        return format!("a No mobility in {rel_x},{rel_y}\n");
    }

    // Exploring with the last people abandons the sector at the update.
    // ref: abandon_askyn() call in explore()
    if !ctx.abandon_askyn(&mut out, &src, item, amount as i32).await {
        out.push_str("1 Explore cancelled.\n");
        return out;
    }
    // The answer may have taken a while: start from the sector as it is now.
    src = match sectors::get_at(ctx.db, abs_x, abs_y).await {
        Ok(Some(s)) if s.own == ctx.cnum && s.items.get(item) >= amount && s.mobil > 0 => s,
        Ok(_) => return format!("{out}a {rel_x},{rel_y} has changed; explore cancelled.\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    };

    // Walk the path first, without changing anything: which sectors we
    // pass, which we claim, and where we stop.  Every unowned sector on
    // the way is claimed (this server's extension of 4.4.1, which claims
    // only the end), but never more sectors than there are people to
    // leave in them.
    let mut cur_x = abs_x;
    let mut cur_y = abs_y;
    let mut steps = 0i32;
    let mut mobility_left = src.mobil as f64;
    let mut claims: Vec<empire_types::sector::Sector> = Vec::new();

    for ch in path_str.chars() {
        if ch == 'h' { break; } // stop
        let dir = match geo::dir_from_char(ch) {
            Some(d) if d != geo::DIR_STOP => d,
            _ => {
                out.push_str(&format!("1 Unknown direction '{}'\n", ch));
                break;
            }
        };
        let (dx, dy) = geo::DIROFF[dir];
        let nx = geo::x_norm(cur_x + dx, ctx.world_x);
        let ny = geo::y_norm(cur_y + dy, ctx.world_y);

        let dest = match sectors::get_at(ctx.db, nx, ny).await {
            Ok(Some(s)) => s,
            Ok(None)    => { out.push_str("1 Off the world\n"); break; }
            Err(e)      => { out.push_str(&format!("a DB error: {e}\n")); break; }
        };
        let dest_rel = ctx.format_xy(dest.x, dest.y);

        if dest.sector_type == SectorType::Sea {
            out.push_str(&format!("1 {dest_rel} is ocean - can't explore there\n"));
            break;
        }
        if dest.own != 0 && dest.own != ctx.cnum {
            out.push_str(&format!(
                "1 {dest_rel} is owned by country {} - can't explore enemy territory\n",
                dest.own
            ));
            break;
        }

        // Mobility: the destination's terrain cost at its efficiency,
        // discounted by any road there; mountains are passable but dear.
        // Stop before going negative, as 4.4.1's move_ground() does.
        let step_cost = dest.mcost(MobType::Move);
        if step_cost < 0.0 {
            out.push_str(&format!("1 {dest_rel} is impassable - can't explore there\n"));
            break;
        }
        if step_cost > mobility_left {
            out.push_str(&format!(
                "1 Not enough mobility to reach {dest_rel} - stopped at {}\n",
                ctx.format_xy(cur_x, cur_y)
            ));
            break;
        }

        mobility_left -= step_cost;
        cur_x = nx;
        cur_y = ny;
        steps += 1;
        if dest.own == 0 && !claims.iter().any(|c| c.x == nx && c.y == ny) {
            claims.push(dest);
            if claims.len() as i32 >= amount as i32 {
                if path_str.len() > steps as usize {
                    out.push_str(&format!(
                        "1 Out of {} to leave behind - stopped at {dest_rel}\n",
                        item.name()
                    ));
                }
                break;
            }
        }
    }

    if steps == 0 {
        out.push_str("1 No sectors explored.\n");
        out.push_str("0 explore\n");
        return out;
    }

    // Take the people out of the source and charge its mobility.
    src.items.add(item, -amount);
    src.mobil = mobility_left.round().clamp(0.0, 127.0) as i8;
    if let Err(e) = sectors::put(ctx.db, &src).await {
        out.push_str(&format!("a DB error updating source: {e}\n"));
        out.push_str("0 explore\n");
        return out;
    }

    // Share them out: an even share in every sector claimed, the rest in
    // the last one.  With nothing claimed they all go to the end sector.
    let n = claims.len() as i16;
    let share = if n > 0 { amount / n } else { 0 };
    let last_drop = amount - share * (n - 1).max(0);
    let nclaims = claims.len();
    for (k, mut claimed) in claims.into_iter().enumerate() {
        let drop = if k + 1 == nclaims { last_drop } else { share };
        // ref: explo() — takeover, then the explorers' own country owns
        // it outright; no mobility until the next update.
        crate::subs::takeover::takeover_sector(&mut claimed, ctx.cnum, 1.0, 0);
        claimed.old_own = ctx.cnum;
        claimed.work = 100;
        claimed.loyal = 0;
        claimed.mobil = 0;
        claimed.items.add(item, drop);
        let rel = ctx.format_xy(claimed.x, claimed.y);
        if let Err(e) = sectors::put(ctx.db, &claimed).await {
            out.push_str(&format!("a DB error claiming {rel}: {e}\n"));
            continue;
        }
        out.push_str(&format!("1 Sector {rel} is now yours; {drop} {} left there.\n", item.name()));
    }

    if n == 0 {
        let final_rel = ctx.format_xy(cur_x, cur_y);
        match sectors::get_at(ctx.db, cur_x, cur_y).await {
            Ok(Some(mut dest)) => {
                let room = dest.item_room(item);
                let put = amount.min(room);
                dest.items.add(item, put);
                if let Err(e) = sectors::put(ctx.db, &dest).await {
                    out.push_str(&format!("a DB error depositing at {final_rel}: {e}\n"));
                } else {
                    out.push_str(&format!("1 {put} {} moved to {final_rel}\n", item.name()));
                }
            }
            Ok(None) => out.push_str(&format!("a Destination {final_rel} vanished\n")),
            Err(e)   => out.push_str(&format!("a DB error at destination: {e}\n")),
        }
    }

    out.push_str("0 explore\n");
    out
}

fn parse_xy(s: &str) -> Option<(i16, i16)> {
    let (xs, ys) = s.split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

fn item_from_str(s: &str) -> Option<Item> {
    match s {
        "civ" | "civil" | "civilians" => Some(Item::Civil),
        "mil" | "milit" | "military"  => Some(Item::Milit),
        "food"                        => Some(Item::Food),
        "gun" | "guns"                => Some(Item::Gun),
        "shell" | "shells"            => Some(Item::Shell),
        "petrol" | "pet"              => Some(Item::Petrol),
        "iron"                        => Some(Item::Iron),
        "dust"                        => Some(Item::Dust),
        "bar" | "bars"                => Some(Item::Bar),
        "oil"                         => Some(Item::Oil),
        "lcm"                         => Some(Item::Lcm),
        "hcm"                         => Some(Item::Hcm),
        "uw" | "utility" | "workers"                          => Some(Item::Uw),
        "rad"                         => Some(Item::Rad),
        s if s.len() == 1 => Item::from_mnemonic(s.chars().next().unwrap()),
        _ => None,
    }
}
