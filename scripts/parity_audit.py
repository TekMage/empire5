#!/usr/bin/env python3
"""Command-surface parity audit: Empire 4.4.1 (C) vs Empire 5 (Rust).

Empire 4.4.1 defines every player command in one table, `player_coms[]`
in src/lib/player/empmod.c.  Empire 5 dispatches commands with a match in
crates/empire-server/src/commands/mod.rs.  This script parses both and
reports which reference commands have no Rust dispatch entry yet.

Usage:
    python3 scripts/parity_audit.py [--ref PATH] [--json OUT] [-v]

Exit status is 0 unless --fail-on-gaps is given, so it can gate CI later.
"""

import argparse
import json
import os
import re
import sys

TABLE_START = "struct cmndstr player_coms[]"
# The syntax strings are C string literals which may contain escaped quotes
# (e.g. "market <COMM|\"all\">") and embedded \n, so the pattern has to allow
# backslash escapes inside the first literal.  Missing that silently dropped
# market/transport/load/lload/unload/edit/show/power/toggle from the audit.
ENTRY_RE = re.compile(
    r'\{\s*"((?:[^"\\]|\\.)+)"\s*,\s*(\d+)\s*,\s*([a-z_0-9]+)\s*,\s*([^}]+?)\},',
    re.S,
)

# Verbs the Rust server handles in session.rs before reaching dispatch().
SESSION_LEVEL = {"quit", "bye"}

# Internal/debug entry in the reference table, not a player-facing feature.
IGNORED = {"__cmd"}

# Functional area per reference command, used to group the report so progress
# can be read at a glance.  Anything unclassified lands in "Uncategorized" so
# new gaps can never hide from the report.
CATEGORY = {}

def _cat(area, names):
    for n in names.split():
        CATEGORY[n] = area

_cat("Unit inspection", """cargo lcargo sstat lstat pstat ndump strength level
    neweff""")
_cat("Nation & world info", """country players financial list motd market ledger
    nuke starvation territory sinfrastructure lost""")
_cat("Navigation & pathing", "path bestpath route survey")
_cat("Map variants", "lmap lbmap pmap pbmap sbmap nmap nbmap sharebmap")
_cat("Economy & production", """improve work convert grind upgrade start stop
    supply bdes""")
_cat("Market & finance", """offer consider collect repay shark set reset cutoff
    payoff""")
_cat("Combat & standing orders", """retreat lretreat anti shoot mine lmine morale
    sabotage fortify""")
_cat("Boarding & transport", """lboard pboard ltend lload lunload transport
    paradrop drop""")
_cat("Nukes & hardening", "arm disarm harden range stockpile")
_cat("Intelligence", "spy skywatch coastwatch")
_cat("Messaging & help", """help apropos headlines newspaper wire wall flash
    reject origin""")
_cat("Session & account", "accept break zdone test")
_cat("Deity", "edit give peek reload setresource setsector swapsector wipe turn")


def build_c_index(empmod_path):
    """Map c_<verb> handler name -> (relative source file, line count)."""
    # empmod.c lives in src/lib/player/, command sources in src/lib/commands/
    root = os.path.join(os.path.dirname(os.path.dirname(empmod_path)), "commands")
    index = {}
    if not os.path.isdir(root):
        return index
    for fn in sorted(os.listdir(root)):
        if not fn.endswith(".c"):
            continue
        path = os.path.join(root, fn)
        try:
            body = open(path, encoding="utf-8", errors="replace").read()
        except OSError:
            continue
        lines = body.count("\n") + 1
        base = os.path.dirname(os.path.dirname(empmod_path))   # src/lib
        for m in re.finditer(
                r"^\s*(?:static\s+)?(?:int|void|long)\s+(c_[a-z_0-9]+)\s*\(",
                body, re.M):
            rel = os.path.relpath(path, base)
            index.setdefault(m.group(1), (rel, lines))
    return index


def c_source_for(func, index):
    hit = index.get(func)
    if not hit:
        return {"file": None, "lines": 0}
    return {"file": hit[0], "lines": hit[1]}


def parse_reference(empmod_path):
    """Return [{name, syntax, cost, func, permit, source}] for player_coms[]."""
    text = open(empmod_path, encoding="utf-8", errors="replace").read()
    index = build_c_index(empmod_path)

    start = text.index(TABLE_START)
    block = text[start:]
    block = block[:block.index("\n};")]

    cmds = []
    for syntax, cost, func, permit in ENTRY_RE.findall(block):
        syntax = syntax.replace('\\"', '"').replace("\\n", " ")
        syntax = " ".join(syntax.split())      # collapse embedded whitespace
        name = syntax.split()[0].strip("<[")   # first word is the verb
        cmds.append({
            "name": name,
            "syntax": syntax,
            "cost": int(cost),
            "func": func,
            "permit": " ".join(permit.split()),
            "source": c_source_for(func, index),
        })
    return cmds


DISPATCH_RE = re.compile(r'^\s*((?:"[a-z]+"\s*\|?\s*)+)\s*=>', re.M)
KEYWORD_RE = re.compile(r'"([a-z]+)"')


def parse_rust(mod_rs_path):
    """Return the set of command verbs the Rust dispatcher recognises."""
    text = open(mod_rs_path, encoding="utf-8", errors="replace").read()
    keys = set()
    for group in DISPATCH_RE.findall(text):
        keys.update(KEYWORD_RE.findall(group))
    return keys



def main():
    ap = argparse.ArgumentParser()
    here = os.path.dirname(os.path.abspath(__file__))
    repo = os.path.dirname(here)
    ap.add_argument("--ref",
                    default=os.path.join(os.path.dirname(repo), "empire4.4.1"),
                    help="path to the empire4.4.1 reference tree")
    ap.add_argument("--json", metavar="OUT",
                    help="also write a machine-readable audit to OUT")
    ap.add_argument("--markdown", metavar="OUT",
                    help="also write a markdown report to OUT")
    ap.add_argument("-v", "--verbose", action="store_true",
                    help="also list ported verbs")
    ap.add_argument("--fail-on-gaps", action="store_true",
                    help="exit 1 if any reference command is still unported")
    args = ap.parse_args()

    empmod = os.path.join(args.ref, "src", "lib", "player", "empmod.c")
    mod_rs = os.path.join(repo, "crates", "empire-server", "src",
                          "commands", "mod.rs")
    for path in (empmod, mod_rs):
        if not os.path.exists(path):
            sys.exit("missing required file: %s" % path)

    ref = parse_reference(empmod)
    rust = parse_rust(mod_rs)

    missing = [c for c in ref
               if c["name"] not in rust and c["name"] not in SESSION_LEVEL
               and c["name"] not in IGNORED]
    session_only = [c for c in ref if c["name"] in SESSION_LEVEL]
    done = [c for c in ref
            if c["name"] in rust and c["name"] not in SESSION_LEVEL]

    for c in missing:
        c["area"] = CATEGORY.get(c["name"], "Uncategorized")

    print("Empire 4.4.1 player commands : %d" % len(ref))
    print("Rust dispatch verbs          : %d" % len(rust))
    print("Ported                       : %d" % len(done))
    print("Session-level                : %d (%s)"
          % (len(session_only), " ".join(sorted(c["name"] for c in session_only))))
    print("MISSING                      : %d" % len(missing))
    print("Unported reference C lines   : ~%d"
          % sum(c["source"]["lines"] for c in missing))

    areas = {}
    for c in missing:
        areas.setdefault(c["area"], []).append(c)

    print("\n%-26s %5s  %s" % ("AREA", "GAP", "COMMANDS"))
    print("-" * 104)
    for area in sorted(areas, key=lambda a: (-len(areas[a]), a)):
        names = " ".join(sorted(c["name"] for c in areas[area]))
        print("%-26s %5d  %s" % (area, len(areas[area]), names))

    print("\n%-16s %-4s %-24s %s" % ("COMMAND", "COST", "REFERENCE SOURCE", "SYNTAX"))
    print("-" * 104)
    for c in sorted(missing, key=lambda c: (-c["source"]["lines"], c["name"])):
        src = c["source"]["file"] or "(shared handler)"
        print("%-16s %-4s %-24s %s"
              % (c["name"], c["cost"], src, c["syntax"][:54]))

    if args.verbose:
        print("\nPorted verbs: %s" % " ".join(sorted(c["name"] for c in done)))

    if args.json:
        with open(args.json, "w", encoding="utf-8") as fh:
            json.dump({
                "reference_total": len(ref),
                "ported": sorted(c["name"] for c in done),
                "session_level": sorted(c["name"] for c in session_only),
                "missing": missing,
            }, fh, indent=2)
        print("\nwrote %s" % args.json)

    if args.markdown:
        write_markdown(args.markdown, ref, rust, done, session_only, missing, areas)
        print("wrote %s" % args.markdown)

    if args.fail_on_gaps and missing:
        sys.exit(1)


def write_markdown(path, ref, rust, done, session_only, missing, areas):
    """Render the audit as a markdown report for docs/PARITY_AUDIT.md."""
    out = []
    out.append("# Command Parity Audit: Empire 4.4.1 vs Empire 5")
    out.append("")
    out.append("Generated by `scripts/parity_audit.py` -- do not hand-edit the")
    out.append("tables; re-run instead:")
    out.append("")
    out.append("```")
    out.append("python3 scripts/parity_audit.py --markdown docs/PARITY_AUDIT.md")
    out.append("```")
    out.append("")
    out.append("| Metric | Count |")
    out.append("|---|---|")
    out.append("| Reference player commands (`player_coms[]`) | %d |" % len(ref))
    out.append("| Rust dispatch verbs (`commands/mod.rs`) | %d |" % len(rust))
    out.append("| Ported | %d |" % len(done))
    out.append("| Handled in `session.rs` (not dispatch) | %d |" % len(session_only))
    out.append("| **Unported** | **%d** |" % len(missing))
    out.append("| Unported reference C lines (approx.) | ~%d |"
               % sum(c["source"]["lines"] for c in missing))
    out.append("")
    out.append("## Gaps by functional area")
    out.append("")
    out.append("| Area | Gap | Commands |")
    out.append("|---|---|---|")
    for area in sorted(areas, key=lambda a: (-len(areas[a]), a)):
        names = ", ".join("`%s`" % n for n in sorted(c["name"] for c in areas[area]))
        out.append("| %s | %d | %s |" % (area, len(areas[area]), names))
    out.append("")
    out.append("## All unported commands")
    out.append("")
    out.append("`Cost` is the reference BTU cost; `Deity` marks commands the")
    out.append("reference gates behind `GOD`.  Sorted by size of the C source.")
    out.append("")
    out.append("| Command | Area | Cost | Deity | Reference source | Syntax |")
    out.append("|---|---|---|---|---|---|")
    for c in sorted(missing, key=lambda c: (c["area"], -c["source"]["lines"], c["name"])):
        src = ("`%s`" % c["source"]["file"]) if c["source"]["file"] else "(shared)"
        deity = "yes" if "GOD" in c["permit"] else ""
        syntax = c["syntax"].replace("|", "\\|")
        out.append("| `%s` | %s | %d | %s | %s | `%s` |"
                   % (c["name"], c["area"], c["cost"], deity, src, syntax[:70]))
    out.append("")
    out.append("## Ported verbs")
    out.append("")
    out.append(", ".join("`%s`" % c["name"] for c in sorted(done, key=lambda c: c["name"])))
    out.append("")

    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, exist_ok=True)
    with open(path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(out))


if __name__ == "__main__":
    main()
