#!/usr/bin/env python3
"""Generate crates/glidex-hv-client/src/arm_id/ftr.rs from a Linux tree.

The aarch64 fit check (spec/32-live-migration.md decision 25) applies
KVM's rule for writing a vCPU's ID registers, which takes each field's
type from the kernel's tables. This reads them from the two files that
hold them and writes the Rust table:

    scripts/dev/gen-arm-ftr.py <linux tree or dir with both files> <version> > \
        crates/glidex-hv-client/src/arm_id/ftr.rs
    cargo fmt --all

The directory needs arch/arm64/tools/sysreg and
arch/arm64/kernel/cpufeature.c (or the two files, `sysreg` and
`cpufeature.c`, side by side). It covers the registers KVM keeps per VM:
op0 3, op1 0, 1 or 3, CRn 0, CRm 0 to 7.
"""

import re
import sys
from pathlib import Path


def find(base: Path, rel: str) -> Path:
    for p in (base / rel, base / Path(rel).name):
        if p.exists():
            return p
    sys.exit(f"no {rel} under {base}")


def parse_sysreg(text: str):
    """Registers' encodings, and symbols: <REG>_<FIELD>_SHIFT, _WIDTH, and
    enum values <REG>_<FIELD>_<NAME>."""
    regs = {}  # name -> (op0, op1, crn, crm, op2)
    fields = {}  # block name -> list of (field, lo, width, enum{name: value})
    refs = []  # (block, SysregFields it takes its fields from)
    block = None
    cur_field = None
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        parts = line.split()
        kw = parts[0]
        if kw == "Sysreg":
            block = parts[1]
            regs[block] = tuple(int(x) for x in parts[2:7])
            fields[block] = []
        elif kw == "SysregFields":
            block = parts[1]
            fields[block] = []
        elif kw in ("EndSysreg", "EndSysregFields"):
            block = None
        elif kw == "Fields":
            # The shared layout may come later in the file.
            refs.append((block, parts[1]))
        elif kw in ("Field", "UnsignedEnum", "SignedEnum", "Enum"):
            hi, _, lo = parts[1].partition(":")
            lo = lo or hi
            cur_field = (parts[2], int(lo), int(hi) - int(lo) + 1, {})
            fields[block].append(cur_field)
        elif kw == "EndEnum":
            cur_field = None
        elif kw.startswith("0b") and cur_field is not None:
            # v7.0 has one malformed value (`0b0002 FEAT_BWE2`); a value
            # skipped here that a table uses is reported as unresolved.
            try:
                cur_field[3][parts[1]] = int(kw[2:], 2)
            except ValueError:
                print(f"skipped {block}.{cur_field[0]} {parts[1]}: {kw}", file=sys.stderr)
    for block, shared in refs:
        # v7.0 names one layout it never defines (`MPAM1_ELx`).
        if shared in fields:
            fields[block].extend(fields[shared])
        else:
            print(f"skipped {block}: no SysregFields {shared}", file=sys.stderr)
    syms = {}
    for name, fl in fields.items():
        for f, lo, width, enum in fl:
            syms[f"{name}_{f}_SHIFT"] = lo
            syms[f"{name}_{f}_WIDTH"] = width
            for e, v in enum.items():
                syms[f"{name}_{f}_{e}"] = v
    return regs, syms


def balanced_args(text: str, start: int):
    """The top-level comma-separated arguments of the call whose `(` is at
    `start`, and the index after its `)`."""
    depth, args, cur, i = 0, [], "", start
    while True:
        c = text[i]
        if c == "(":
            depth += 1
            if depth > 1:
                cur += c
        elif c == ")":
            depth -= 1
            if depth == 0:
                args.append(cur.strip())
                return args, i + 1
            cur += c
        elif c == "," and depth == 1:
            args.append(cur.strip())
            cur = ""
        else:
            cur += c
        i += 1


def value(tok: str, syms):
    tok = " ".join(tok.split())
    if re.fullmatch(r"-?(0x[0-9a-fA-F]+|\d+)", tok):
        return int(tok, 0)
    if tok in syms:
        return syms[tok]
    raise KeyError(tok)


def parse_cpufeature(text: str, syms):
    tables, unresolved = {}, set()
    for m in re.finditer(r"static const struct arm64_ftr_bits (\w+)\[\] = \{(.*?)\n\};", text, re.S):
        name, body = m.group(1), m.group(2)
        out = []
        for c in re.finditer(r"\b(S_)?ARM64_FTR_BITS\(", body):
            args, _ = balanced_args(body, c.end() - 1)
            _vis, _strict, kind, shift, width, safe = args
            try:
                out.append((bool(c.group(1)), kind, value(shift, syms), value(width, syms), value(safe, syms)))
            except KeyError as e:
                unresolved.add(f"{name}: {e.args[0]}")
        tables[name] = out
    owner = {}
    regs_block = re.search(r"arm64_ftr_regs\[\] = \{(.*?)\n\};", text, re.S).group(1)
    for c in re.finditer(r"\bARM64_FTR_REG(?:_OVERRIDE)?\(", regs_block):
        args, _ = balanced_args(regs_block, c.end() - 1)
        owner[args[0].removeprefix("SYS_")] = args[1].lstrip("&")
    # A register with its own struct (CTR_EL0): `{ SYS_X, &arm64_ftr_reg_y }`
    # and `struct arm64_ftr_reg arm64_ftr_reg_y = { ... .ftr_bits = ftr_z`.
    named = dict(re.findall(r"struct arm64_ftr_reg (\w+) = \{.*?\.ftr_bits\s*=\s*(\w+)", text, re.S))
    for reg, st in re.findall(r"\{\s*SYS_(\w+),\s*&(\w+)\s*\}", regs_block):
        if st in named:
            owner[reg] = named[st]
    if unresolved:
        sys.exit("unresolved symbols:\n  " + "\n  ".join(sorted(unresolved)))
    return tables, owner


def in_range(enc):
    op0, op1, crn, crm, _ = enc
    return op0 == 3 and op1 in (0, 1, 3) and crn == 0 and crm <= 7


KINDS = {
    "FTR_EXACT": "Exact",
    "FTR_LOWER_SAFE": "LowerSafe",
    "FTR_HIGHER_SAFE": "HigherSafe",
    "FTR_HIGHER_OR_ZERO_SAFE": "HigherOrZeroSafe",
}


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    base, version = Path(sys.argv[1]), sys.argv[2]
    regs, syms = parse_sysreg(find(base, "arch/arm64/tools/sysreg").read_text())
    tables, owner = parse_cpufeature(find(base, "arch/arm64/kernel/cpufeature.c").read_text(), syms)
    print(f"""//! Arm ID registers and their fields' types, generated from Linux
//! {version}'s `arch/arm64/tools/sysreg` and `arch/arm64/kernel/cpufeature.c`
//! by `scripts/dev/gen-arm-ftr.py`: don't edit by hand. Only the
//! registers KVM keeps per VM (op0 3, op1 0, 1 or 3, CRn 0, CRm 0 to 7).

use super::{{Ftr, FtrKind::*, IdReg}};

pub(super) const REGS: &[IdReg] = &[""")
    for name, enc in sorted(regs.items(), key=lambda kv: kv[1]):
        if not in_range(enc):
            continue
        table = owner.get(name)
        if table is None:
            fields = "None"
        else:
            items = "".join(
                f"\n            Ftr {{ shift: {s}, width: {w}, signed: {str(sg).lower()}, kind: {KINDS[k]}, safe: {v} }},"
                for sg, k, s, w, v in tables[table]
            )
            fields = f"Some(&[{items}\n        ])"
        op0, op1, crn, crm, op2 = enc
        print(f"    IdReg {{\n        name: \"{name}\",\n        enc: ({op0}, {op1}, {crn}, {crm}, {op2}),\n        fields: {fields},\n    }},")
    print("];")


if __name__ == "__main__":
    main()
