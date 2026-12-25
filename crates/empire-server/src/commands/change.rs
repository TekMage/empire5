// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 1986-2021, Dave Pare, Jeff Bailey, Thomas Ruschak,
//               Ken Stevens, Steve McClure, Markus Armbruster
// Copyright (C) 2024-2026, Dave Nye
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.
//
// Ported from: src/lib/commands/chan.c

// "change" command — change country name or representative name.
//
// Usage: change country <new-name>
//        change representative <new-name>
//        change password <new-password> [<country-number>]
//
// Changing the country name costs 10% of current cash for active nations.
// Changing the representative name or the password is always free.
// Only a deity may give a country number.
//
// In 4.4.1 the representative name is the password, stored and logged as
// plain text.  Here they are separate, and only a bcrypt hash is stored.

use empire_db::nations;
use empire_types::nation::NatStatus;
use crate::subs::nat_util::name_problem;
use super::ctx::CmdCtx;

const USAGE: &str = "a Usage: change country|representative <new-name>, or change password <new-password>\n";

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let Some((which, value)) = args.trim().split_once(' ') else {
        return USAGE.to_string();
    };
    let which = which.to_lowercase();
    let new_name = value.trim();

    if matches!(which.as_str(), "password" | "passwd" | "pass") {
        return change_password(new_name, ctx).await;
    }
    if let Some(problem) = name_problem(new_name) {
        return format!("a {problem}.\n");
    }

    let mut nat = ctx.nat.clone();

    match which.as_str() {
        "country" | "name" | "c" | "n" => {
            // For active nations, charge 10% of current money.
            let charge = if nat.status == NatStatus::Active && !ctx.is_deity && nat.money > 0 {
                nat.money / 10
            } else {
                0
            };

            // Ensure the name isn't already taken.
            match nations::natbyname(ctx.db, new_name).await {
                Ok(Some(existing)) if existing.cnum != ctx.cnum => {
                    return format!("1 Country name '{}' is already in use.\n0 change\n", new_name);
                }
                Err(e) => return format!("a DB error: {e}\n"),
                _ => {}
            }

            if charge > 0 {
                nat.money -= charge;
            }
            nat.name = new_name.to_string();
            if let Err(e) = nations::put(ctx.db, &nat).await {
                return format!("a DB error: {e}\n");
            }
            let msg = if charge > 0 {
                format!("1 Country name changed to '{}' (cost: ${charge}).\n0 change\n", nat.name)
            } else {
                format!("1 Country name changed to '{}'.\n0 change\n", nat.name)
            };
            msg
        }
        "representative" | "rep" | "r" | "p" => {
            nat.representative = new_name.to_string();
            if let Err(e) = nations::put(ctx.db, &nat).await {
                return format!("a DB error: {e}\n");
            }
            format!("1 Representative name changed to '{}'.\n0 change\n", nat.representative)
        }
        _ => USAGE.to_string(),
    }
}

async fn change_password(value: &str, ctx: &CmdCtx<'_>) -> String {
    let words: Vec<&str> = value.split_whitespace().collect();
    let (password, cnum) = match words[..] {
        [pw] => (pw, ctx.cnum),
        [pw, who] if ctx.is_deity => match who.parse::<u8>() {
            Ok(c) => (pw, c),
            Err(_) => return format!("a '{who}' is not a country number\n"),
        },
        _ => return "a Usage: change password <new-password> (no spaces in the password)\n".to_string(),
    };
    if let Some(problem) = nations::passwd_problem(password) {
        return format!("a {problem}.\n");
    }
    match nations::get_by_cnum(ctx.db, cnum).await {
        Ok(Some(n)) if n.status == NatStatus::Visitor =>
            return "a Visitors share one login without a password.\n".to_string(),
        Ok(Some(n)) if n.status != NatStatus::Unused => {}
        Ok(_) => return format!("a There is no country {cnum}\n"),
        Err(e) => return format!("a DB error: {e}\n"),
    }
    if let Err(e) = nations::set_passwd(ctx.db, cnum, password).await {
        return format!("a DB error: {e}\n");
    }
    if cnum == ctx.cnum {
        "1 Password changed.\n0 change\n".to_string()
    } else {
        format!("1 Password of country {cnum} changed.\n0 change\n")
    }
}
