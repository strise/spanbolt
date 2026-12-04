#!/usr/bin/env python3
"""Writes pg/fmgr_builtins.txt: the PostgreSQL builtins the shim's fmgr table keeps.

PostgreSQL's fmgrtab.c lists every internal function (~3,000) so that fmgr can call one by OID.
That table is the only thing keeping most of the backend linked in: storage, executor, replication
and the SQL-callable functions over them. The table keeps what Spanner's PostgreSQL dialect
supports and what spanner_pg reaches by OID (patches/spanner_pg.patch passes this list to
Gen_fmgrtab.pl --keep); the `why` column says which rule kept each:

  pg.*         every function the emulator's PostgreSQL catalog maps a GoogleSQL function to
               (codegen/emulator_postgresql_catalog.textproto): Spanner's supported functions.
  type         the input, output, send, receive, typmod and subscript functions of every type in
               pg_type.dat. Parse analysis coerces literals through them (`'1 day'::interval`,
               `numeric(10,2)`), and array_in/record_in call the element type's.
  operator     the function behind every operator in pg_operator.dat.
  support      the btree and hash support functions in pg_amproc.dat (comparison, hashing).
  tablesample  the TABLESAMPLE method handlers, which parse analysis calls.
  F_           every builtin spanner_pg's own C++ names by its fmgroids.h constant (the
               evaluators' CheckedOidFunctionCall*, the translator's constant handling), and the
               ones PostgreSQL's sources (src/) call through FunctionCall*/fmgr_info* by constant.

The translator rejects SQL naming a function the catalog doesn't map before fmgr is reached; a call
by OID to a builtin missing from the table is a NOT_FOUND error, never a different answer.
Regenerate after bumping the emulator (and check with --check):

  cd native/googlesql && bazelisk build //:libgooglesql_shim.so && python3 pg/fmgr_builtins.py
"""
import argparse
import pathlib
import re
import sys

HERE = pathlib.Path(__file__).resolve().parent
NATIVE = HERE.parent
EMULATOR = "external/+http_archive+spanner_emulator"


def blocks(path):
    """The entries of a PostgreSQL .dat file, as {key: value}."""
    text = path.read_text()
    out = []
    for blk in re.findall(r"^\{(.*?)\},?$", text, re.S | re.M):
        out.append(dict(re.findall(r"(\w+) => '((?:[^'\\]|\\.)*)'", blk)))
    return out


def builtins(*dats):
    """oid -> (proname, prosrc, prorettype) of the internal, non-aggregate functions: the rows
    Gen_fmgrtab.pl writes to fmgrtab.c."""
    rows = {}
    for dat in dats:
        for p in blocks(dat):
            if p.get("prolang", "internal") != "internal" or p.get("prokind", "f") == "a":
                continue
            rows[int(p["oid"])] = (p["proname"], p.get("prosrc", p["proname"]), p.get("prorettype"))
    return rows


def keep(pg, gen):
    # PostgreSQL's pg_proc.dat plus Spanner's (generated from the emulator's catalog), as the
    # generate_fmgr_sources genrule reads them.
    rows = builtins(pg / "src/include/catalog/pg_proc.dat", gen / "codegen/pg_proc.dat")
    by_name = {}
    for oid, (name, _, _) in rows.items():
        by_name.setdefault(name, set()).add(oid)
    kept = {}

    def add(oids, why):
        for oid in oids:
            if oid in rows:
                kept.setdefault(oid, why)

    def named(value):  # a regproc: `name` or `name(argtypes)`
        return by_name.get(value.split("(")[0], ())

    cat = pg / "src/include/catalog"
    for t in blocks(cat / "pg_type.dat"):
        for col in ("typinput", "typoutput", "typreceive", "typsend", "typmodin", "typmodout",
                    "typsubscript"):
            if t.get(col, "-") != "-":
                add(named(t[col]), "type")
    for o in blocks(cat / "pg_operator.dat"):
        add(named(o.get("oprcode", "-")), "operator")
    for a in blocks(cat / "pg_amproc.dat"):
        if a.get("amprocfamily", "").startswith(("btree/", "hash/")):
            add(named(a["amproc"]), "support")

    # TABLESAMPLE: parse analysis calls the method's handler (GetTsmRoutine).
    add([oid for oid, (_, _, ret) in rows.items() if ret == "tsm_handler"], "tablesample")

    catalog = (pg / "codegen/emulator_postgresql_catalog.textproto").read_text()
    for name in re.findall(r'name_path: "pg"\s+name_path: "(\w+)"', catalog):
        add(by_name.get(name, ()), "pg.*")

    fmgroids = (gen / "src/backend/utils/fmgroids.h").read_text()
    constants = {k: int(v) for k, v in re.findall(r"#define (F_\w+) (\d+)", fmgroids)}
    call = re.compile(r"(?:FunctionCall\w*|fmgr_info\w*)\s*\(\s*(F_\w+)")
    for f in sorted(pg.rglob("*")):
        rel = f.relative_to(pg).as_posix()
        if "_test" in f.name or f.suffix not in (".c", ".cc", ".h"):
            continue
        text = f.read_text(errors="replace")
        if rel.startswith("src/"):
            # PostgreSQL's own code: the builtins it calls by OID. Its other F_ constants are
            # comparisons (planner, heap AM) for code spanner_pg doesn't run.
            refs = call.findall(text)
        else:
            refs = re.findall(r"\bF_\w+", text)
        for c in refs:
            if c in constants:
                add([constants[c]], "F_")
    return rows, kept


def render(rows, kept):
    lines = [
        "# The PostgreSQL builtins the shim's fmgr table keeps (oid, C function, why).",
        "# Generated by pg/fmgr_builtins.py from the pinned emulator release; do not edit.",
    ]
    lines += [f"{oid} {rows[oid][1]} {why}" for oid, why in sorted(kept.items())]
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--emulator", type=pathlib.Path, default=NATIVE / "bazel-googlesql" / EMULATOR,
                    help="the patched emulator sources (default: from the Bazel output base)")
    ap.add_argument("--gen", type=pathlib.Path,
                    default=NATIVE / "bazel-bin" / EMULATOR / "third_party/spanner_pg",
                    help="spanner_pg's generated files: fmgroids.h, codegen/pg_proc.dat "
                    "(default: bazel-bin)")
    ap.add_argument("--out", type=pathlib.Path, default=HERE / "fmgr_builtins.txt")
    ap.add_argument("--check", action="store_true", help="fail if --out is out of date")
    args = ap.parse_args()
    rows, kept = keep(args.emulator / "third_party/spanner_pg", args.gen)
    text = render(rows, kept)
    if args.check:
        if args.out.read_text() != text:
            sys.exit(f"{args.out} is out of date: run {pathlib.Path(__file__).name}")
        print(f"{args.out.name} is up to date ({len(kept)} of {len(rows)} builtins)")
        return
    args.out.write_text(text)
    print(f"{args.out}: {len(kept)} of {len(rows)} builtins", file=sys.stderr)


if __name__ == "__main__":
    main()
