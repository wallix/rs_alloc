#!/usr/bin/env python3
"""Check the TLS model of allocator hot paths in a built x86-64 ELF.

usage: tools/tls-hotpath.py --model ie|le BINARY SYMBOL...

For each SYMBOL (an exported name, or the tail of a Rust v0 symbol such as
`__rust_alloc`), the hot function is the symbol's own code, followed through
forwarding thunks (short functions that only jump on). The closure is the hot
function plus every function it reaches by tail jump (`jmp <function>`) whose
name is rs_alloc's. The check fails when:

- the hot function accesses no TLS (the fast path does not read the heap
  slot, or the symbol is a forwarder this script cannot follow);
- the closure calls `__tls_get_addr` or an out-of-line TLS accessor (a short
  function whose body reads `%fs:`);
- a `%fs:` access in the closure is not of MODEL:
  - `ie`: the offset is loaded from a GOT slot carrying R_X86_64_TPOFF64,
    as `mov SLOT(%rip),%R; ... %fs:DISP(%R)` (also through register copies),
    `mov SLOT(%rip),%R; ... add %fs:0,%R` or
    `mov %fs:0,%R; add SLOT(%rip),%R`;
  - `le`: the offset is an immediate: `%fs:-0xNN`, `mov $IMM,%R; ... %fs:(%R)`
    or `mov %fs:0,%R; lea -0xNN(%R),%R`.

Needs objdump and readelf (binutils).
"""
import argparse
import re
import subprocess
import sys

FUNC = re.compile(r"^([0-9a-f]+) <(.+)>:$")
INSN = re.compile(r"^\s*([0-9a-f]+):\s+(.*)$")
# Prefixes such as GD's `data16 data16 rex.W call` or `addr32 call` included.
TARGET = re.compile(r"^(?:[\w.]+\s+)*?(jmp|call)\s+([0-9a-f]+) <([^>]+)>")
GOT = re.compile(r"0x[0-9a-f]+\(%rip\),(%\w+)\s+# ([0-9a-f]+) <")
ACCESSOR_MAX = 12


def disassemble(path):
    out = subprocess.run(
        ["objdump", "-d", "-w", "--no-show-raw-insn", path],
        check=True, capture_output=True, text=True,
    ).stdout
    funcs, names = {}, {}
    cur = None
    for line in out.splitlines():
        m = FUNC.match(line)
        if m:
            cur = int(m.group(1), 16)
            funcs.setdefault(cur, [])
            names.setdefault(cur, m.group(2))
            continue
        m = INSN.match(line)
        if m and cur is not None:
            text = m.group(2).strip()
            if text and not text.startswith(("int3", "nop", "data16 cs nop", "cs nop", "xchg   %ax,%ax")):
                funcs[cur].append(text)
    return funcs, names


def symbols(path):
    out = subprocess.run(
        ["nm", "--defined-only", path], capture_output=True, text=True
    ).stdout
    out += subprocess.run(
        ["nm", "-D", "--defined-only", path], capture_output=True, text=True
    ).stdout
    syms = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[1] in "TtWi":
            syms.setdefault(parts[2], int(parts[0], 16))
    return syms


def tpoff_slots(path):
    out = subprocess.run(
        ["readelf", "-rW", path], check=True, capture_output=True, text=True
    ).stdout
    return {
        int(l.split()[0], 16)
        for l in out.splitlines()
        if "R_X86_64_TPOFF64" in l and re.match(r"^[0-9a-f]+\s", l)
    }


def resolve(name, syms):
    if name in syms:
        return syms[name]
    # v0 prefixes an identifier that starts with `_` with one more `_`.
    tail = re.compile(r"\d_?" + re.escape(name) + r"$")
    hits = {a for s, a in syms.items() if tail.search(s)}
    if len(hits) != 1:
        sys.exit(f"tls-hotpath: {name}: {len(hits)} matching symbols")
    return hits.pop()


def writes(insn, reg):
    """Whether `insn` writes `reg` (AT&T: the destination is the last operand)."""
    ops = insn.split("#")[0].split(None, 1)
    return len(ops) == 2 and ops[1].rstrip().endswith("," + reg)


def fs_accesses(insns):
    return [i for i, t in enumerate(insns) if "%fs:" in t]


def is_accessor(insns):
    return len(insns) <= ACCESSOR_MAX and bool(fs_accesses(insns)) and any(
        t.startswith("ret") for t in insns
    )


def offset_load(insns, i, r, tpoff):
    """The model of the TLS offset in `r` at insns[i], from the last write to
    it before, in address order, through register copies: a heuristic that
    ignores control flow, and fails rather than guesses (None)."""
    for u in reversed(insns[:i]):
        if not writes(u, r):
            continue
        g = GOT.search(u)
        if u.startswith("mov") and g and g.group(1) == r:
            return "ie" if int(g.group(2), 16) in tpoff else f"GOT slot without TPOFF64: {u}"
        if re.match(rf"mov\s+\$-?0x[0-9a-f]+,{r}$", u):
            return "le"
        c = re.match(rf"mov\s+(%\w+),{r}$", u)
        if c:
            r = c.group(1)
            continue
        break
    return None


def classify(insns, i, tpoff):
    """The TLS model of the `%fs:` access at insns[i]: 'ie', 'le' or why not."""
    t = insns[i]
    m = re.search(r"%fs:(-?0x[0-9a-f]+)\b(?!\()", t)
    if m and int(m.group(1), 16) == 0:
        reg = re.search(r"%fs:0x0,(%\w+)", t)
        if not reg:
            return f"unknown thread-pointer use: {t}"
        r = reg.group(1)
        # `add %fs:0,%R`: the thread pointer added to an offset already in R.
        if t.startswith("add"):
            return offset_load(insns, i, r, tpoff) or f"no offset load for {r}: {t}"
        # The next write to the register applies the offset.
        for u in insns[i + 1 :]:
            if not writes(u, r):
                continue
            g = GOT.search(u)
            if u.startswith("add") and g and g.group(1) == r:
                return "ie" if int(g.group(2), 16) in tpoff else f"GOT slot without TPOFF64: {u}"
            if re.match(rf"(lea\s+-0x[0-9a-f]+\({r}\),{r}$|add\s+\$-?0x[0-9a-f]+,{r}$|sub\s+\$0x[0-9a-f]+,{r}$)", u):
                return "le"
            break
        return f"thread pointer {r} with no TLS offset applied: {t}"
    if m:
        return "le"
    # `%fs:(%R)` or `%fs:DISP(%R)`, R holding the offset.
    reg = re.search(r"%fs:(?:-?0x[0-9a-f]+)?\((%\w+)\)", t)
    if not reg:
        return f"unknown %fs form: {t}"
    r = reg.group(1)
    return offset_load(insns, i, r, tpoff) or f"no offset load for {r}: {t}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--model", choices=["ie", "le"], required=True)
    ap.add_argument("binary")
    ap.add_argument("symbols", nargs="+")
    a = ap.parse_args()

    funcs, names = disassemble(a.binary)
    syms = symbols(a.binary)
    tpoff = tpoff_slots(a.binary) if a.model == "ie" else set()
    bad = []

    def tail_jumps(addr):
        for t in funcs[addr]:
            m = TARGET.match(t)
            if m and m.group(1) == "jmp":
                dst = int(m.group(2), 16)
                if dst in funcs and dst != addr:
                    yield dst

    for sym in a.symbols:
        hot = resolve(sym, syms)
        chain = [names.get(hot, hex(hot))]
        while hot in funcs and not fs_accesses(funcs[hot]) and len(funcs[hot]) <= 8:
            nxt = list(tail_jumps(hot))
            if len(nxt) != 1:
                break
            hot = nxt[0]
            chain.append(names[hot])
        if hot not in funcs:
            bad.append(f"{sym}: no code at {hot:#x}")
            continue
        if not fs_accesses(funcs[hot]):
            bad.append(f"{sym}: hot function {names[hot]} accesses no TLS")
        seen, todo = set(), [hot]
        while todo:
            f = todo.pop()
            if f in seen:
                continue
            seen.add(f)
            for i, t in enumerate(funcs[f]):
                m = TARGET.match(t)
                if m and m.group(1) == "call":
                    dst = int(m.group(2), 16)
                    if "__tls_get_addr" in m.group(3):
                        bad.append(f"{sym}: {names[f]} calls __tls_get_addr")
                    elif dst in funcs and is_accessor(funcs[dst]):
                        bad.append(f"{sym}: {names[f]} calls the TLS accessor {names[dst]}")
                if "%fs:" in t:
                    kind = classify(funcs[f], i, tpoff)
                    if kind != a.model:
                        bad.append(f"{sym}: {names[f]}: not {a.model}: {kind}")
            todo += [d for d in tail_jumps(f) if "rs_alloc" in names[d]]
        n = sum(len(fs_accesses(funcs[f])) for f in seen)
        print(f"{sym}: {' -> '.join(chain)}; {len(seen)} functions by tail jump, {n} %fs accesses")

    if bad:
        for b in bad:
            print(f"FAIL {b}", file=sys.stderr)
        sys.exit(f"tls-hotpath: {a.binary}: not {a.model} on the hot path")
    print(f"tls-hotpath: {a.binary}: {a.model} on every hot path")


if __name__ == "__main__":
    main()
