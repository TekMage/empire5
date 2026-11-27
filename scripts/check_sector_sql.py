#!/usr/bin/env python3
"""Sanity-check the sector upsert SQL: column count == placeholder count."""
import re
import sys
import pathlib

src = pathlib.Path("crates/empire-db/src/sectors.rs").read_text()

ok = True
for stmt in re.finditer(
    r"INSERT OR REPLACE INTO sectors \\\s*\(([^)]*)\) \\\s*VALUES\(([?,]+)strftime",
    src,
    re.S,
):
    cols = [c.strip() for c in stmt.group(1).split(",")]
    ph = stmt.group(2).count("?")
    # updated_at is supplied by strftime(), not a placeholder.
    expect = len(cols) - 1
    status = "OK" if ph == expect else "MISMATCH"
    if ph != expect:
        ok = False
    print(f"{status}: {len(cols)} columns, {expect} placeholders, {ph} '?' found")

# Every bound value must line up with a placeholder too.
for fn in re.finditer(r"pub async fn (put|put_many)\b(.*?)\n(?=pub |\Z)", src, re.S):
    binds = len(re.findall(r"\.bind\(", fn.group(2)))
    print(f"{fn.group(1)}(): {binds} .bind() calls")

sys.exit(0 if ok else 1)
