#!/usr/bin/env python3
"""Unsafe census by file, syntactic form and kind, with a per-(file, form) ratchet.

The sibling `tools/unsafe-census.sh` counts lines and holds the TOTAL. This
counts `unsafe` TOKENS (comments and string literals removed) and sorts each
into one of:

  forms: block, fn, fn-ptr (an `unsafe fn(..)` type), impl, trait,
         extern (an `unsafe extern` declaration block), attr (`unsafe(..)`),
         other
  kinds: production, test (inside a `#[test]`/`#[cfg(test)]`-gated item),
         mock (prim/mock.rs, Miri only), tooling (the bench, oracle,
         upstream-tests and wasm-fixture crates)

The production count per (file, form) is held against
`tools/unsafe-forms-baseline.txt`: it may only go down. Moving a site from one
form or file to another is a rise somewhere, so it must be re-baselined in the
commit that makes it, with the UNSAFE.md row describing the sites as they are.

Informational, not ratcheted: the lines spanned by production `unsafe {}`
blocks and the unary dereferences inside them, which make an artificial
regrouping of blocks visible. Unsafe CALLS are not counted: telling them from
safe calls needs type information.

Usage:
  unsafe-forms.py           # print the census, check the ratchet
  unsafe-forms.py --update  # rewrite the baseline (deliberate act)
  unsafe-forms.py --report  # print the census only
"""
import os
import re
import sys
from collections import defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BASELINE = os.path.join(ROOT, "tools", "unsafe-forms-baseline.txt")
TOOLING_CRATES = {
    "rs_alloc_bench",
    "rs_alloc_oracle",
    "rs_alloc_upstream_tests",
    "rs_alloc_wasm",
}
# Budgets reported apart: the Rust-facing surface (the core and the safe API)
# is the reduction target; the C boundary is counted and ratcheted, not reduced.
GROUPS = [
    ("Rust-facing (rs_alloc + rs_alloc_api)", {"rs_alloc", "rs_alloc_api"}),
    ("C boundary (rs_alloc_ffi + rs_alloc_override)", {"rs_alloc_ffi", "rs_alloc_override"}),
]
MOCK_FILES = {"crates/rs_alloc/src/prim/mock.rs"}
FORMS = ["block", "fn", "fn-ptr", "impl", "trait", "extern", "attr", "other"]
KINDS = ["production", "test", "mock", "tooling"]

TOKEN = re.compile(
    r"""
    (?P<ws>\s+)
  | (?P<lcomment>//[^\n]*)
  | (?P<bcomment>/\*)
  | (?P<rawstr>b?r(?P<hashes>\#*)")
  | (?P<str>b?")
  | (?P<char>b?'(?:[^'\\\n]|\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.))')
  | (?P<lifetime>'[A-Za-z_][A-Za-z0-9_]*)
  | (?P<ident>r\#[A-Za-z_][A-Za-z0-9_]*|[A-Za-z_][A-Za-z0-9_]*)
  | (?P<num>[0-9][0-9A-Za-z_.]*)
  | (?P<punct>::|->|=>|.)
    """,
    re.VERBOSE | re.DOTALL,
)


def tokens(src):
    """Yield (kind, text, line). Strings become one STR token."""
    i, line, n = 0, 1, len(src)
    while i < n:
        m = TOKEN.match(src, i)
        kind = m.lastgroup if m.lastgroup != "hashes" else "rawstr"
        if m.group("rawstr") is not None:
            kind = "rawstr"
        start_line = line
        if kind == "bcomment":
            depth, j = 1, m.end()
            while depth and j < n:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            line += src.count("\n", i, j)
            i = j
            continue
        if kind == "rawstr":
            close = '"' + m.group("hashes")
            j = src.find(close, m.end())
            j = n if j < 0 else j + len(close)
            line += src.count("\n", i, j)
            i = j
            yield ("str", "STR", start_line)
            continue
        if kind == "str":
            j = m.end()
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            j += 1
            line += src.count("\n", i, j)
            i = j
            yield ("str", "STR", start_line)
            continue
        text = m.group(0)
        line += text.count("\n")
        i = m.end()
        if kind in ("ws", "lcomment"):
            continue
        if kind == "char":
            yield ("str", "CHAR", start_line)
            continue
        yield (kind, text, start_line)


def cfg_is_test_only(toks):
    """Whether a cfg predicate (token list) holds only under `test`."""

    def parse(k):
        # Returns (is_test_only, next index).
        name = toks[k][1]
        k += 1
        if k < len(toks) and toks[k][1] == "(":
            args, k = [], k + 1
            while toks[k][1] != ")":
                if toks[k][1] == ",":
                    k += 1
                    continue
                if toks[k][0] == "ident" and k + 1 < len(toks) and toks[k + 1][1] == "=":
                    args.append(False)
                    k += 3
                    continue
                r, k = parse(k)
                args.append(r)
            k += 1
            if name == "all":
                return any(args), k
            if name == "any":
                return bool(args) and all(args), k
            return False, k
        return name == "test", k

    try:
        return parse(0)[0]
    except IndexError:
        return False


def attr_is_test(body):
    """`body` is the token list inside `#[ ... ]`."""
    if len(body) == 1 and body[0][1] == "test":
        return True
    if len(body) > 2 and body[0][1] == "cfg" and body[1][1] == "(":
        return cfg_is_test_only(body[2:-1])
    return False


def classify(path, rel):
    with open(path, encoding="utf-8") as fh:
        toks = list(tokens(fh.read()))
    sites = []  # (form, is_test, line)
    blocks = []  # (is_test, lines, derefs)
    depth = 0
    test_depths = []  # bracket depths at which a test-gated item body closes
    pending = None  # depth of an attribute waiting for its item
    whole_file_test = False
    open_blocks = []  # [start_line, depth_after_open, derefs, is_test]
    k = 0
    while k < len(toks):
        kind, text, line = toks[k]
        in_test = whole_file_test or bool(test_depths) or pending is not None
        if text == "#" and k + 1 < len(toks) and toks[k + 1][1] in ("[", "!"):
            inner = toks[k + 1][1] == "!"
            j = k + 2 if inner else k + 1
            # toks[j] is "["; collect to the matching "]".
            d, body, j = 0, [], j
            while j < len(toks):
                t = toks[j][1]
                if t in "([{" and toks[j][0] == "punct":
                    d += 1
                elif t in ")]}" and toks[j][0] == "punct":
                    d -= 1
                    if d == 0:
                        break
                body.append(toks[j])
                j += 1
            body = body[1:]  # drop "["
            # attr-form unsafe sites live inside attributes.
            for b_i, b in enumerate(body):
                if b[1] == "unsafe":
                    sites.append(("attr", in_test, b[2]))
            if attr_is_test(body):
                if inner:
                    whole_file_test = True
                elif pending is None:
                    pending = depth
            k = j + 1
            continue
        if kind == "punct" and text in "([{":
            if text == "{" and pending is not None and depth == pending:
                test_depths.append(depth)
                pending = None
            depth += 1
        elif kind == "punct" and text in ")]}":
            depth -= 1
            if text == "}" and open_blocks and open_blocks[-1][1] == depth + 1:
                start, _, derefs, is_test = open_blocks.pop()
                blocks.append((is_test, line - start + 1, derefs))
            if test_depths and test_depths[-1] == depth:
                test_depths.pop()
            if pending is not None and depth < pending:
                pending = None
        elif kind == "punct" and text in ";," and pending is not None and depth == pending:
            pending = None
        elif kind == "punct" and text == "*" and open_blocks and toks[k + 1][1] not in ("const", "mut"):
            prev = toks[k - 1]
            if prev[0] == "punct" and prev[1] not in (")", "]", "}", "?"):
                open_blocks[-1][2] += 1
            elif prev[0] == "ident" and prev[1] in ("return", "in", "let", "mut", "if", "match", "while", "else", "break"):
                open_blocks[-1][2] += 1
        elif kind == "ident" and text == "unsafe":
            form = "other"
            nxt = toks[k + 1][1] if k + 1 < len(toks) else ""
            j = k + 1
            if nxt == "extern":
                j += 1
                if j < len(toks) and toks[j][0] == "str":
                    j += 1
                nxt2 = toks[j][1] if j < len(toks) else ""
                if nxt2 == "{":
                    form = "extern"
                elif nxt2 == "fn":
                    form = "fn" if toks[j + 1][0] == "ident" else "fn-ptr"
            elif nxt == "{":
                form = "block"
                open_blocks.append([line, depth + 1, 0, in_test])
            elif nxt == "fn":
                form = "fn" if toks[k + 2][0] == "ident" else "fn-ptr"
            elif nxt in ("impl", "trait"):
                form = nxt
            elif nxt == "(":
                form = "attr"
            sites.append((form, in_test, line))
        k += 1
    kind_of = lambda is_test: "test" if is_test else file_kind(rel)
    return (
        [(form, kind_of(t), line) for form, t, line in sites],
        [(kind_of(t), lines, derefs) for t, lines, derefs in blocks],
    )


def file_kind(rel):
    if rel in MOCK_FILES:
        return "mock"
    if rel.split("/")[1] in TOOLING_CRATES:
        return "tooling"
    return "production"


def census():
    files = []
    for dirpath, _, names in os.walk(os.path.join(ROOT, "crates")):
        for name in names:
            path = os.path.join(dirpath, name)
            rel = os.path.relpath(path, ROOT)
            if name.endswith(".rs") and "/src/" in rel and "/target/" not in rel:
                files.append((rel, path))
    out = {}
    for rel, path in sorted(files):
        out[rel] = classify(path, rel)
    return out


def production_forms(data):
    counts = defaultdict(int)
    for rel, (sites, _) in data.items():
        for form, kind, _ in sites:
            if kind == "production":
                counts[(rel, form)] += 1
    return counts


def report(data):
    by_crate = defaultdict(lambda: defaultdict(int))
    total = defaultdict(int)
    print("unsafe sites per file (tokens; comments and strings excluded)")
    print()
    hdr = "%-52s %5s %5s %5s %5s  | prod: " % ("file", "prod", "test", "mock", "tool")
    print(hdr + " ".join("%6s" % f for f in FORMS) + "  | blk-lines derefs")
    for rel, (sites, blocks) in data.items():
        kinds = defaultdict(int)
        forms = defaultdict(int)
        for form, kind, _ in sites:
            kinds[kind] += 1
            total[kind] += 1
            by_crate[rel.split("/")[1]][kind] += 1
            if kind == "production":
                forms[form] += 1
        prod_blocks = [b for b in blocks if b[0] == "production"]
        lines = sum(b[1] for b in prod_blocks)
        derefs = sum(b[2] for b in prod_blocks)
        if not sites:
            print("%-52s %5s" % (rel[len("crates/"):], "-"))
            continue
        print(
            "%-52s %5d %5d %5d %5d  |       " % (rel[len("crates/"):], kinds["production"], kinds["test"], kinds["mock"], kinds["tooling"])
            + " ".join("%6s" % (forms[f] or ".") for f in FORMS)
            + "  | %9d %6d" % (lines, derefs)
        )
    print()
    print("per crate:")
    for crate in sorted(by_crate):
        c = by_crate[crate]
        print("  %-26s " % crate + "  ".join("%s %d" % (k, c[k]) for k in KINDS if c[k]))
    print()
    for label, crates in GROUPS:
        print("production, %s: %d" % (label, sum(by_crate[c]["production"] for c in crates)))
    forms_total = defaultdict(lambda: defaultdict(int))
    for sites, _ in data.values():
        for form, kind, _ in sites:
            forms_total[kind][form] += 1
    allblocks = [b for _, (_, bl) in data.items() for b in bl if b[0] == "production"]
    print()
    print(
        "total: %d sites; production %d, test %d, mock %d, tooling %d"
        % (sum(total.values()), total["production"], total["test"], total["mock"], total["tooling"])
    )
    for kind in KINDS:
        print("%s by form: " % kind + ", ".join("%s %d" % (f, forms_total[kind][f]) for f in FORMS if forms_total[kind][f]))
    if allblocks:
        print(
            "production blocks: %d, spanning %d lines (max %d), %d unary derefs inside"
            % (len(allblocks), sum(b[1] for b in allblocks), max(b[1] for b in allblocks), sum(b[2] for b in allblocks))
        )
    return total


def write_baseline(counts):
    with open(BASELINE, "w") as fh:
        fh.write("# Production unsafe sites per (file, form): tools/unsafe-forms.py --update\n")
        for (rel, form), n in sorted(counts.items()):
            fh.write("%6d  %-7s %s\n" % (n, form, rel))


def read_baseline():
    counts = {}
    with open(BASELINE) as fh:
        for raw in fh:
            if raw.startswith("#") or not raw.strip():
                continue
            n, form, rel = raw.split()
            counts[(rel, form)] = int(n)
    return counts


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else "check"
    data = census()
    report(data)
    cur = production_forms(data)
    if mode == "--report":
        return 0
    if mode == "--update":
        write_baseline(cur)
        print("forms baseline updated: %d production sites in %d (file, form) cells" % (sum(cur.values()), len(cur)))
        return 0
    if not os.path.exists(BASELINE):
        print("no baseline at %s; run with --update" % BASELINE)
        return 2
    base = read_baseline()
    risen = [(key, base.get(key, 0), n) for key, n in sorted(cur.items()) if n > base.get(key, 0)]
    fallen = [(key, n, cur.get(key, 0)) for key, n in sorted(base.items()) if cur.get(key, 0) < n]
    print()
    for (rel, form), b, c in fallen:
        print("  down  %-7s %s: %d -> %d" % (form, rel, b, c))
    for (rel, form), b, c in risen:
        print("  UP    %-7s %s: %d -> %d" % (form, rel, b, c))
    if risen:
        print(
            "\nFORM RATCHET FAILED: production unsafe rose in %d (file, form) cell(s).\n"
            "Moving a site between files or forms is a rise where it lands: describe the\n"
            "sites in their file's row of crates/rs_alloc/UNSAFE.md (purpose, invariant),\n"
            "then run `task unsafe:census:update` in the same commit." % len(risen)
        )
        return 1
    if fallen:
        print("production unsafe DECREASED. Run `task unsafe:census:update` to lock in the gain.")
    print("FORM RATCHET OK: %d production sites (baseline %d)" % (sum(cur.values()), sum(base.values())))
    return 0


if __name__ == "__main__":
    sys.exit(main())
