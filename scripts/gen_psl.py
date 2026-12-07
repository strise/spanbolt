#!/usr/bin/env python3
"""Convert an upstream public_suffix_list.dat into the form spanbolt embeds.

Usage: python3 scripts/gen_psl.py UPSTREAM.dat REVISION > crates/sql/src/public_suffix_list_prod.dat

REVISION is the publicsuffix/list commit the file was taken from, written into the header.
Comments are dropped (the PRIVATE DOMAINS markers stay), IDN labels become punycode (xn--)
labels, and the MPL-2.0 header is kept.
"""

import sys


def label(l: str) -> str:
    if l.isascii():
        return l
    return "xn--" + l.lower().encode("punycode").decode("ascii")


def main() -> None:
    src, rev = sys.argv[1], sys.argv[2]
    out = [
        f"// The Public Suffix List at publicsuffix/list {rev} (Cloud Spanner's answers),",
        "// with comments dropped and IDN rules converted to punycode (xn--) labels.",
        "// This Source Code Form is subject to the terms of the Mozilla Public",
        "// License, v. 2.0. If a copy of the MPL was not distributed with this",
        "// file, You can obtain one at https://mozilla.org/MPL/2.0/.",
    ]
    with open(src, encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if "===BEGIN PRIVATE DOMAINS===" in line or "===END PRIVATE DOMAINS===" in line:
                out.append(line)
                continue
            if not line or line.startswith("//"):
                continue
            rule = line.split()[0]
            out.append(".".join(label(l) for l in rule.split(".")))
    sys.stdout.write("\n".join(out) + "\n")


if __name__ == "__main__":
    main()
