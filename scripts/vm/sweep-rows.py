#!/usr/bin/env python3
"""Rows of the P3b sweep tables (docs/write-plan-p3b.md, bead T5, census A).

    python3 -I scripts/vm/sweep-rows.py <collate-dir> --coll genleg|gen --out <file> [--self-check]
    python3 -I scripts/vm/sweep-rows.py <collate-dir> --coll genleg|gen --pairs --out <file>

Writes one line per row: `seq<TAB>family<TAB>hex`, hex = the UTF-16 code units of
the value, 4 hex digits each (the empty string is an empty field), so no text
encoding crosses the VM boundary. Reads the committed `index_codes_*.txt` tables
(line i of a first-256 table is char i; line j of an ext table is char 0x100+j
with U+D800..U+DFFF skipped). Deterministic: no randomness but a fixed LCG.
Rows whose family starts with `long:` go to t_sweep2, the rest to t_sweep.
With --pairs, the rows of t_pair instead: every classified unit (and every
surrogate pair) followed by U+00E9 and U+0001, an international and an
unprintable unit proven in both collations, so a unit's effect on the
extra-code and unprintable offsets is compared row by row
(`tests_text_keys.rs` `PAIR_REF`).
No third-party modules.
"""
import argparse
import collections
import itertools
import os
import re
import sys

MAX_UNITS = 255
CLASSES = "SIUPZX"


def hex_bytes(s):
    if not s:
        return b""
    if len(s) % 2:  # codesToBytes: a stripped leading 0 is restored
        s = "0" + s
    return bytes.fromhex(s)


class Ch(object):
    """One table line: class letter and the code bytes that matter."""

    __slots__ = ("c", "cls", "inline", "extra", "mod", "flag", "unp")

    def __init__(self, c, line):
        self.c, self.cls = c, line[0]
        f = line[1:].split(",")
        self.inline = self.extra = self.unp = b""
        self.mod = self.flag = 0
        if self.cls in "SIZ":
            self.inline = hex_bytes(f[0])
        if self.cls in "IZ" and len(f) > 1:
            self.extra = hex_bytes(f[1])
        if self.cls == "Z":
            self.flag = 1 if f[2] == "1" else 2  # CRAZY_CODE_1 / CRAZY_CODE_2
        if self.cls == "P":
            self.mod = hex_bytes(f[0])[0]
        if self.cls == "U":
            self.unp = hex_bytes(f[0])


def load(dirname, coll):
    first = open(os.path.join(dirname, "index_codes_%s.txt" % coll)).read().splitlines()
    ext = open(os.path.join(dirname, "index_codes_ext_%s.txt" % coll)).read().splitlines()
    if len(first) != 256 or len(ext) != 0x10000 - 0x100 - 0x800:
        sys.exit("sweep-rows: unexpected table sizes %d / %d" % (len(first), len(ext)))
    chars = [Ch(i, l) for i, l in enumerate(first)]
    j = 0
    for c in range(0x100, 0x10000):
        if 0xD800 <= c <= 0xDFFF:
            continue
        chars.append(Ch(c, ext[j]))
        j += 1
    return chars


class Rows(object):
    def __init__(self):
        self.rows = []  # (family, units)

    def add(self, fam, units):
        units = list(units)
        if len(units) > MAX_UNITS:
            raise ValueError("%s: %d units" % (fam, len(units)))
        self.rows.append((fam, units))


def pairs(n):
    return [(0xD800 + i, 0xDC00 + i) for i in range(n)]


def build(chars, coll):
    t = [ch for ch in chars if ch.c != 0]
    by = {k: [ch for ch in t if ch.cls == k] for k in CLASSES}
    a, b = ord("a"), ord("b")
    S = by["S"]
    I = by["I"]
    U = by["U"]
    P = by["P"]
    X = [ch for ch in by["X"] if ch.c >= 0x100] or by["X"]
    Z1 = [ch for ch in by["Z"] if ch.flag == 1 and not ch.extra]
    Z2 = [ch for ch in by["Z"] if ch.flag == 2 and not ch.extra]
    Zn = [ch for ch in by["Z"] if not ch.extra]  # alternating flags below
    Zx = [ch for ch in by["Z"] if ch.extra]
    Zmix = [z for pair in zip(Z1, Z2) for z in pair]
    I1 = [ch for ch in I if len(ch.extra) == 1]
    Im = [ch for ch in I if len(ch.extra) > 1] or I1
    Ilow = [ch for ch in I if min(ch.extra) <= 2]
    Iwide = [ch for ch in I if len(ch.inline) >= 2] or I
    S2 = [ch for ch in S if len(ch.inline) >= 2 and ch.c >= 0x4E00]
    Sasc = [ch for ch in S if 0x41 <= ch.c <= 0x7A and chr(ch.c).isalpha()]
    # Wrap-prone: the P modifier adds with wrap-around to the last extra byte.
    Iwrap = sorted(I, key=lambda ch: -ch.extra[-1])
    Pwrap = sorted(P, key=lambda ch: -ch.mod)
    wrap_pairs, trim_pairs = [], []
    for i in Iwrap:
        for p in Pwrap:
            s = i.extra[-1] + p.mod
            if s >= 0x100:
                wrap_pairs.append((i, p))
                if (s & 0xFF) <= 2:
                    trim_pairs.append((i, p))
    r = Rows()
    A = lambda n: [a] * n  # noqa: E731  n plain letters 'a'
    cyc = lambda lst, k: lst[k % len(lst)].c  # noqa: E731

    # --- per unit (A1) -------------------------------------------------------
    for ch in t:
        r.add("unit:" + ch.cls, [ch.c])
    # --- surrogates (A10): every high and low unit, in valid pairs -----------
    for h, l in pairs(1024):
        r.add("surrogate", [h, l])
    for i, (h, _) in enumerate(pairs(1024)):
        r.add("surrogate-mix", [h, 0xDC00 + (i * 37) % 1024])
    for i in range(0, 1024, 16):
        h, l = pairs(1024)[i]
        r.add("surrogate-ctx", [a, h, l, b])
        r.add("surrogate-ctx", [I[i % len(I)].c, h, l])
        r.add("surrogate-ctx", [h, l, h, l])
    # --- empty, trailing spaces (A7), ignored-only (X) ----------------------
    r.add("empty", [])
    sp = 0x20
    for k in range(1, 11):
        r.add("trailing-space:%d" % k, [a, b, ord("c")] + [sp] * k)
    r.add("trailing-space:max", [a] + [sp] * 254)
    for k in list(range(1, 9)) + [127, 255]:
        r.add("spaces-only:%d" % k, [sp] * k)
    for k in (1, 2, 3):
        r.add("trailing-space-class:I", [I[0].c] + [sp] * k)
        r.add("trailing-space-class:Z", [Zn[0].c] + [sp] * k)
        r.add("trailing-space-class:U", [U[0].c] + [sp] * k)
        r.add("trailing-space-class:P", [a, P[0].c] + [sp] * k)
    r.add("inner-space", [a, sp, b])
    r.add("leading-space", [sp, a])
    r.add("spaces-between", [a, sp, sp, sp, b, sp])
    for k in list(range(1, 11)) + [255]:
        r.add("ignored-only:%d" % k, [cyc(X, i) for i in range(k)])
    for k in range(0, 21):
        r.add("Xlead:%d" % k, [cyc(X, i) for i in range(k)] + [a, b])
        r.add("Xtail:%d" % k, [a, b] + [cyc(X, i) for i in range(k)])
    for k in range(0, 41):  # I X^k I: charOffset counts only units with inline bytes
        r.add("Xgap:%d" % k, [I[0].c] + [cyc(X, i) for i in range(k)] + [I[1].c])
        r.add("Xgap-S:%d" % k, [a] + [cyc(X, i) for i in range(k)] + [I[2].c, b])
    for i in range(min(40, len(X))):
        r.add("Xbetween-I", [I[i % len(I)].c, X[i].c, I[(i + 5) % len(I)].c])
        r.add("Xbetween-U", [U[i % len(U)].c, X[i].c, a])
    # --- S baseline -----------------------------------------------------------
    for w in ("abc", "ABC", "Abc", "aBc", "abd", "ab", "a", "abcabc", "zzz", "a1", "A1", "1a", "a-b", "a b"):
        r.add("S-word", [ord(x) for x in w])
    for n in range(1, 256, 1):
        r.add("Srun:%d" % n, [cyc(Sasc, i) for i in range(n)])
    for n in range(1, 256):
        r.add("Srun-ext:%d" % n, [cyc(S2, i * 7) for i in range(n)])
    # --- I (A3) ---------------------------------------------------------------
    for k in range(0, 255):
        r.add("I@offset:%d" % k, A(k) + [I1[0].c])
        r.add("I2@offset:%d" % k, A(k) + [Im[0].c])
        r.add("I-rot@offset:%d" % k, A(k) + [cyc(I, k * 13)])
    for n in range(1, 65):
        r.add("Irun:%d" % n, [cyc(I1, i * 5) for i in range(n)])
    for n in range(65, 256):
        r.add("Irun-long:%d" % n, [cyc(Im, i * 3) for i in range(n)])
    for k in range(0, 41):
        r.add("I-then-S:%d" % k, [I[0].c] + A(k) + [I[1].c] + A(2))
    # extras <= 0x02: inside (extra stream 02 xx) and at the end after a wrap-trim
    for i in range(min(12, len(Ilow))):
        r.add("extras-low-inside", [Ilow[i].c])
        r.add("extras-low-inside", [Ilow[i].c, a, I1[i].c])
        r.add("extras-low-inside", [a, Ilow[i].c, I1[i].c, b])
    for n in range(1, 7):
        r.add("extras-low-inside-run:%d" % n, [cyc(Ilow, i) for i in range(n)] + [I1[0].c])
    for i, (ic, pc) in enumerate(trim_pairs[:48]):
        r.add("extras-trim-end", [ic.c, pc.c])
        r.add("extras-trim-end", [a, ic.c, pc.c])
        r.add("extras-trim-end", [I1[i % len(I1)].c, ic.c, pc.c, b])
    # --- P (A3): modifier of the last extra byte ------------------------------
    for i, p in enumerate(P):
        r.add("P@0", [p.c, a])
        r.add("P@0-then-I", [p.c, cyc(I, i)])
        r.add("P@gt0-noextra:k1", [a, p.c])
        r.add("P@gt0-noextra:k5", A(5) + [p.c])
        r.add("P@gt0-after-I", [cyc(I1, i), p.c])
    r.add("P@0-run", [p.c for p in P[:2]] + [a])
    r.add("P@0-run", [P[0].c] * 3)
    for k in range(0, 21):
        r.add("P@gt0-noextra-offset:%d" % k, A(k) + [Pwrap[0].c, b])
        r.add("P@gt0-after-I-offset:%d" % k, A(k) + [Iwrap[0].c, Pwrap[0].c])
    for i, (ic, pc) in enumerate(wrap_pairs[:96]):
        r.add("Pwrap-I", [ic.c, pc.c])
        r.add("Pwrap-I", [a, ic.c, pc.c, b])
    for i in range(min(8, len(Iwrap))):
        for j in range(min(8, len(Pwrap))):
            r.add("Pwrap-top", [Iwrap[i].c, Pwrap[j].c])
    # --- U (A4) ---------------------------------------------------------------
    for k in range(0, 255):
        r.add("U@pos:%d" % k, A(k) + [cyc(U, k)])
    for n in range(1, 65):
        r.add("UafterI:%d" % n, [cyc(I1, i) for i in range(n)] + [cyc(U, n)])
    for k in range(0, 31):
        r.add("UafterI-offset:%d" % k, A(k) + [I[0].c, U[k % len(U)].c])
        r.add("UafterI-offset-then:%d" % k, A(k) + [I[0].c, U[k % len(U)].c, I[1].c, b])
    for i in range(min(60, len(P))):
        r.add("UafterP@0", [P[i].c, cyc(U, i)])
        r.add("UafterP@gt0", [a, P[i].c, cyc(U, i)])
        r.add("UafterP@0-I", [P[i].c, cyc(U, i), cyc(I, i)])
    for k in range(0, 21):
        r.add("UafterP@gt0-offset:%d" % k, A(k) + [P[0].c, U[0].c, b])
        r.add("UafterIP-offset:%d" % k, A(k) + [Iwrap[0].c, Pwrap[0].c, U[0].c])
        r.add("U-then-I:%d" % k, [U[0].c] + A(k) + [I[0].c, b])
        r.add("U-I-U:%d" % k, [a, U[1 % len(U)].c] + A(k) + [I[1].c, U[0].c])
    for n in range(1, 256):
        r.add("Urun:%d" % n, [cyc(U, i) for i in range(n)])
    for n in range(1, 128):
        r.add("Urun-mixed:%d" % n, [x for i in range(n) for x in (cyc(U, i), cyc(S, i * 11))])
    # --- Z (A5) ---------------------------------------------------------------
    for n in range(1, 256):
        r.add("Zrun:%d" % n, [cyc(Zmix, i) for i in range(n)])
        r.add("Zrun-code2:%d" % n, [cyc(Z2, i) for i in range(n)])
    for n in range(1, 65):
        r.add("Zrun-code1:%d" % n, [cyc(Z1, i) for i in range(n)])
    for k in range(0, 41):
        r.add("Z@offset:%d" % k, A(k) + [Zmix[0].c])
        r.add("Zcount-S:%d" % k, [Zmix[0].c, Zmix[1].c, Zmix[2].c] + A(k))
    for k in range(0, 200, 7):
        r.add("Zcount-S:%d" % (100 + k), [Zmix[3].c] + A(k))
    for n in range(1, 41):
        r.add("ZU:%d" % n, [cyc(Zmix, i) for i in range(n)] + [cyc(U, n)])
        r.add("ZU-code2:%d" % n, [cyc(Z2, i) for i in range(n)] + [cyc(U, n)])
        r.add("UZ:%d" % n, [cyc(U, n)] + [cyc(Zmix, i) for i in range(n)])
    for n in range(1, 41):
        r.add("Zextra:%d" % n, [cyc(Zx, i) for i in range(n)])
    for k in range(0, 31):
        r.add("Zextra@offset:%d" % k, A(k) + [cyc(Zx, k)])
    for i in range(min(40, len(Zx))):
        r.add("Zextra-I", [Zx[i].c, cyc(I, i)])
        r.add("Zextra-I", [cyc(I, i), Zx[i].c, b])
        r.add("Zextra-Zcrazy", [Zx[i].c, cyc(Zmix, i)])
        r.add("Zextra-P", [Zx[i].c, cyc(P, i)])
        r.add("Zextra-U", [a, Zx[i].c, cyc(U, i)])
    for n in range(1, 41):
        r.add("ZI-interleave:%d" % n, [x for i in range(n) for x in (cyc(Zmix, i), cyc(I, i))])
        r.add("ZIextra-interleave:%d" % n, [x for i in range(n) for x in (cyc(Zx, i), cyc(I, i))])
    # --- section layout (A6): which of extra / crazy / unprintable exist -----
    E_, C_, U_ = [I[0].c], [Z1[0].c], [U[0].c]
    Ct = [Z2[0].c]  # all CODE_2: the crazy codes trim to nothing, crazy stays true
    Et = [trim_pairs[0][0].c, trim_pairs[0][1].c] if trim_pairs else [I[0].c]
    combos = {
        "none": [],
        "extra": E_,
        "crazy": C_,
        "unprint": U_,
        "extra+crazy": E_ + C_,
        "extra+unprint": E_ + U_,
        "crazy+unprint": C_ + U_,
        "extra+crazy+unprint": E_ + C_ + U_,
        "crazy-trimmed": Ct,
        "crazy-trimmed+extra": E_ + Ct,
        "crazy-trimmed+unprint": Ct + U_,
        "extra-trimmed": Et,
        "extra-trimmed+crazy": Et + C_,
        "extra-trimmed+unprint": Et + U_,
        "extra-trimmed+crazy+unprint": Et + C_ + U_,
    }
    for name, mid in sorted(combos.items()):
        for pre, post in ((0, 0), (1, 0), (0, 1), (3, 2), (20, 5), (60, 60)):
            r.add("sections:" + name, A(pre) + mid + A(post))
        r.add("sections:" + name, mid + mid)
        r.add("sections:" + name, mid[::-1] if mid else [a, b])
    # --- combinations --------------------------------------------------------
    reps = [Sasc[0].c, I[0].c, U[0].c, P[0].c, Zmix[0].c]
    for perm in itertools.permutations(reps):
        r.add("combo:perm", list(perm))
    reps2 = [Sasc[1].c, I[1].c, U[1].c, P[1].c, Zx[0].c]
    for perm in itertools.permutations(reps2):
        r.add("combo:perm-extra", list(perm))
    seed = 12345
    pools = [S, I, U, P, Zmix, Zx, X, Sasc, Iwrap[:20], Pwrap[:20]]
    for _ in range(600):
        seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
        n = 1 + (seed >> 8) % 40
        v = []
        for _ in range(n):
            seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
            pool = pools[(seed >> 8) % len(pools)]
            seed = (seed * 1103515245 + 12345) & 0x7FFFFFFF
            v.append(pool[(seed >> 8) % len(pool)].c)
        r.add("combo:rand", v)
    for w in ("Case Twin", "CASE twin", "case twin", "\u00c9COLE", "\u00e9cole", "\u00c9cole", "\u00c4\u00d6\u00dc", "\u00e4\u00f6\u00fc", "Stra\u00dfe", "STRASSE"):
        r.add("case-word", [ord(x) for x in w])

    # --- long rows (F21, A9) -> t_sweep2 --------------------------------------
    def lb(units):
        by_c = {ch.c: ch for ch in t}
        n = 2  # flag + END_TEXT
        for u in units:
            ch = by_c[u]
            n += len(ch.inline) + 4 * len(ch.unp)
            n += len(ch.extra)
        return n

    long_rows = []

    def add_long(kind, k, units):
        long_rows.append(("long:%s:%d" % (kind, k), units))

    for v in range(8):
        add_long("cjk", v, [cyc(S2, v * 255 + i * 3) for i in range(255)])
        add_long("accent", v, [cyc(Iwide, v * 255 + i * 3) for i in range(255)])
        add_long("Z", v, [cyc(Zmix, v * 13 + i) for i in range(255)])
        add_long("U", v, [cyc(U, v * 13 + i) for i in range(255)])
        add_long("mixed", v, [cyc([S2, Iwide, Zmix, U][(i + v) % 4], i * 7 + v) for i in range(255)])
    # Pairs sharing a 250..254 char prefix, differing at the end: only after key byte 508.
    for m in (1, 2, 3, 4, 5):
        pre = [cyc(S2, i * 11) for i in range(255 - m)]
        for k in range(3):
            add_long("digest", m * 10 + k, pre + [cyc(S2, 5000 + k * 17 + j) for j in range(m)])
    # Same prefix, last unit I with equal inline but different extras: differs past the END only.
    groups = collections.defaultdict(list)
    for ch in Iwide:
        groups[ch.inline].append(ch)
    twins = [g for g in groups.values() if len({x.extra for x in g}) > 1][:6]
    pre = [cyc(S2, i * 13) for i in range(254)]
    for k, g in enumerate(twins):
        seen = []
        for ch in g:
            if ch.extra not in [x.extra for x in seen]:
                seen.append(ch)
        for ch in seen[:2]:
            add_long("digestx", k, pre + [ch.c])
    # Prefix of unprintables: bytes 0..508 equal, the last unit differs.
    for k in range(3):
        add_long("digestU", k, [cyc(U, 3) for _ in range(254)] + [cyc(U, k)])
    seen_val = set()
    for fam, v in long_rows:
        key = (fam.split(":")[1], tuple(v))
        if key in seen_val:
            raise ValueError("duplicate long value " + fam)
        seen_val.add(key)
        if lb(v) < 511:
            raise ValueError("%s: key lower bound %d <= 510" % (fam, lb(v)))
        r.add(fam, v)
    return r, len(long_rows)


PAIR_REF = [0x00E9, 0x0001]


def build_pairs(chars):
    rows = []
    for ch in chars:
        if ch.c != 0:
            rows.append(("pair:" + ch.cls, [ch.c] + PAIR_REF))
    for h, l in pairs(1024):
        rows.append(("pair:surrogate", [h, l] + PAIR_REF))
    return rows


def hexu(units):
    return "".join("%04X" % u for u in units)


def table(rows):
    cnt = collections.OrderedDict()
    for fam, _ in rows:
        k = re.sub(r":[A-Za-z]?\d+$", "", fam)
        cnt[k] = cnt.get(k, 0) + 1
    return cnt


# Every "Proof family" of census A (matched as a family key or its prefix).
REQUIRED = [
    "unit:S", "unit:I", "unit:U", "unit:P", "unit:Z", "unit:X", "surrogate", "I@offset", "I2@offset", "Irun",
    "Irun-long", "Zextra", "Zextra@offset", "extras-low-inside", "extras-trim-end", "Xbetween-I", "Xgap",
    "Pwrap-I", "Pwrap-top", "P@0", "P@gt0-noextra", "P@gt0-after-I", "U@pos", "UafterI", "UafterP@0",
    "UafterP@gt0", "UafterIP-offset", "U-then-I", "Urun", "Zrun", "Zrun-code2", "Zrun-code1", "ZU",
    "sections:none", "sections:extra", "sections:crazy", "sections:unprint", "sections:extra+crazy",
    "sections:extra+unprint", "sections:crazy+unprint", "sections:extra+crazy+unprint",
    "sections:crazy-trimmed", "sections:extra-trimmed", "trailing-space", "ignored-only", "empty",
    "long:cjk", "long:accent", "long:Z", "long:U", "long:mixed", "long:digest", "long:digestx",
]


def self_check(rows, ch_count, n_long, coll):
    cnt = table(rows)
    width = max(len(k) for k in cnt)
    print("rows per family (parameter suffix folded), %s:" % coll)
    for k, v in cnt.items():
        print("  %-*s %6d" % (width, k, v))
    total = len(rows)
    print("total %d rows; t_sweep=%d t_sweep2=%d" % (total, total - n_long, n_long))
    bad = []
    fams = set(fam for fam, _ in rows)
    for req in REQUIRED:
        if not any(f == req or f.startswith(req + ":") for f in fams):
            bad.append("no rows for family " + req)
    units = sum(1 for f, _ in rows if f.startswith("unit:"))
    if units != ch_count:
        bad.append("unit rows %d, classified units %d" % (units, ch_count))
    surr = set(u for f, v in rows if f == "surrogate" for u in v)
    if len(surr) != 2048:
        bad.append("surrogate units covered: %d of 2048" % len(surr))
    if n_long < 20:
        bad.append("only %d long rows" % n_long)
    for fam, v in rows:
        if 0 in v or len(v) > MAX_UNITS:
            bad.append("bad row " + fam)
        for i, u in enumerate(v):
            if 0xD800 <= u <= 0xDBFF and not (i + 1 < len(v) and 0xDC00 <= v[i + 1] <= 0xDFFF):
                bad.append("unpaired high surrogate in " + fam)
            if 0xDC00 <= u <= 0xDFFF and not (i > 0 and 0xD800 <= v[i - 1] <= 0xDBFF):
                bad.append("unpaired low surrogate in " + fam)
    for b in bad[:20]:
        print("FAIL:", b)
    print("self-check:", "FAILED" if bad else "ok")
    return not bad


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("collate_dir")
    ap.add_argument("--coll", required=True, choices=("genleg", "gen"))
    ap.add_argument("--out", required=True)
    ap.add_argument("--self-check", action="store_true")
    ap.add_argument("--pairs", action="store_true")
    args = ap.parse_args()
    chars = load(args.collate_dir, args.coll)
    if args.pairs:
        with open(args.out, "w", newline="\n") as f:
            for seq, (fam, units) in enumerate(build_pairs(chars), 1):
                f.write("%d\t%s\t%s\n" % (seq, fam, hexu(units)))
        return
    rows, n_long = build(chars, args.coll)
    # t_sweep rows first, then the long: rows (t_sweep2).
    ordered = [x for x in rows.rows if not x[0].startswith("long:")] + [x for x in rows.rows if x[0].startswith("long:")]
    with open(args.out, "w", newline="\n") as f:
        for seq, (fam, units) in enumerate(ordered, 1):
            f.write("%d\t%s\t%s\n" % (seq, fam, hexu(units)))
    if args.self_check:
        ok = self_check(ordered, sum(1 for ch in chars if ch.c != 0), n_long, args.coll)
        sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
