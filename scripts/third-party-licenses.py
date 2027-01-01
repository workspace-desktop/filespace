#!/usr/bin/env python3
"""Write the licenses of all the software that is built into the program, for its packages.

    scripts/third-party-licenses.py > FILE

Fails if a crate has a license that isn't known here, or one whose text it doesn't bring along.
"""

import json
import os
import re
import subprocess
import sys
import textwrap
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent

# We make packages for these. The list has the crates of both, because one source archive is for all.
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]

# How to recognize a text. Of several licenses that a crate offers, the first one here is taken.
KNOWN = {
    "Apache-2.0": "apache license version 2.0",
    "MIT": "permission is hereby granted, free of charge, to any person obtaining a copy of this software",
    "BSD-2-Clause": "redistributions in binary form must reproduce",
    "BSD-3-Clause": "neither the name",
    "ISC": "permission to use, copy, modify, and/or distribute this software for any purpose",
    "Zlib": "this software is provided 'as-is', without any express or implied warranty",
    "Unicode-3.0": "unicode license v3",
    "MPL-2.0": "mozilla public license version 2.0",
    "CC0-1.0": "cc0 1.0 universal",
    "Unlicense": "this is free and unencumbered software released into the public domain",
    "OFL-1.1": "sil open font license",
    "Ubuntu-font-1.0": "ubuntu font licence",
}
OTHERS = {
    "GPL": "gnu general public license",
    "LGPL": "gnu lesser general public license",
    "Unicode data": "of the unicode data files",
}

MIT = """\
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE."""

BSD_2 = """\
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE."""

UNLICENSE = """\
This is free and unencumbered software released into the public domain.

Anyone is free to copy, modify, publish, use, compile, sell, or distribute
this software, either in source code form or as a compiled binary, for any
purpose, commercial or non-commercial, and by any means.

In jurisdictions that recognize copyright laws, the author or authors of this
software dedicate any and all copyright interest in the software to the public
domain. We make this dedication for the benefit of the public at large and to
the detriment of our heirs and successors. We intend this dedication to be an
overt act of relinquishment in perpetuity of all present and future rights to
this software under copyright law.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN
ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

For more information, please refer to <https://unlicense.org/>"""

STANDARD = {"MIT": MIT, "BSD-2-Clause": BSD_2, "Unlicense": UNLICENSE}
# What is above the text in the repositories of the crates that don't bring it along.
NOTICES = {
    "Inflector": "Copyright 2017 Josh Teeter",
    "midly": "",
    "pulp-wasm-simd-flag": "Copyright (c) 2021 sarah",
    "rustysynth": """\
MeltySynth:
Copyright (C) 2021 Nobuaki Tanaka

RustySynth:
Copyright (C) 2022 Nobuaki Tanaka""",
}

# License texts under other names, and what a crate contains without saying so.
MORE_FILES = {"epaint_default_fonts": ["fonts/Hack-Regular.txt"]}
# Two fonts only say inside the font file who has the copyright.
FONTS = {
    ("epaint_default_fonts", "OFL.txt"): "Noto Emoji: Copyright 2013 Google Inc. All Rights Reserved.\n\n",
    ("epaint_default_fonts", "UFL.txt"): "Ubuntu Light: Copyright 2011 Canonical Ltd.\n\n",
}
# To notice if the search through the source files misses something: somebody it has to find.
AUTHORS_IN_SOURCES = {
    "color_quant": "Anthony Dekker",
    "image": "Independent JPEG Group",
    "pulldown-cmark": "2018 Google LLC",
    "ring": "The OpenSSL Project Authors",
    "rustls-webpki": "Rafael Fernández López",
    "zstd-sys": "2013-2016, Yann Collet",
}
# What a crate brings along is available under this or a license that is shown.
ALTERNATIVES = [("self_cell", "LICENSE-GPLv2"), ("zstd-sys", "COPYING")]
MORE_TEXTS = {
    "egui-phosphor": (
        "Phosphor Icons (in egui-phosphor)",
        f"MIT License\n\nCopyright (c) 2020-2021 Phosphor Icons\n\n{MIT}",
    )
}


def built_in_crates():
    """Without those that are only needed for the tests or for building."""
    targets = [f"--target={target}" for target in TARGETS]
    edges = "--edges=normal,no-proc-macro"
    tree = run("cargo", "tree", "--locked", edges, "--prefix=none", "--format={p}", *targets)
    names = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
    targets = [f"--filter-platform={target}" for target in TARGETS]
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version=1", *targets))
    crates = [
        crate
        for crate in metadata["packages"]
        if (crate["name"], f"v{crate['version']}") in names and crate["id"] != metadata["resolve"]["root"]
    ]
    assert len(crates) == len(names) - 1
    return sorted(crates, key=lambda crate: (crate["name"], crate["version"]))


def run(*command):
    return subprocess.run(command, cwd=REPO, check=True, stdout=subprocess.PIPE, text=True).stdout


def plain(text):
    """Without line breaks, comment signs and typographic quotes, to compare texts."""
    text = text.replace("‘", "'").replace("’", "'").lower()
    text = re.sub(r"^\s*(//|#|\*)+", " ", text, flags=re.M)
    return re.sub(r"\s+", " ", text).replace("version 2.0, january 2004", "version 2.0").strip()


def kinds(text):
    text = plain(text)
    found = {name for name, part in (KNOWN | OTHERS).items() if part in text}
    return found - {"BSD-2-Clause"} if "BSD-3-Clause" in found else found


def files_in(folder):
    for path, folders, files in os.walk(folder):
        folders[:] = sorted(f for f in folders if f not in ("tests", "examples", "benches"))
        yield from (Path(path, name) for name in sorted(files))


def is_license(path):
    name = path.name.lower()
    return (
        re.match(r"(licen[sc]e|copying|copyright|notice|unlicense|ofl\b|ufl\b)", name)
        or ("license" in name and name.endswith((".txt", ".md")))
        or path.parent.name == "LICENSES"
    )


COMMENT = re.compile(r"/\*.*?\*/|(?:^[ \t]*(?://|;|#+(?!\S))[^\n]*\n)+", re.M | re.S)
SIGNS = re.compile(r"^[ \t]*(/\*+!?|\*+/|\*+(?!\S)|//+!?|;+|#+)? ?(// ?)?|\s*\*+/$", re.M)
COPYRIGHT = re.compile(
    r"^\W*(portions )?copyright(\W+\w+){2}|copyright.{0,25}\d{4}|(\(c\)|©)\s*\d{4}", re.M | re.I
)


def notices_in(source):
    """The comments that say who has the copyright, without the signs that make them comments."""
    comments = filter(COPYRIGHT.search, COMMENT.findall(source))
    return [SIGNS.sub("", comment).strip() for comment in comments]


def of_crate(crate):
    """The licenses that count for a crate, the texts to show for them, and who has the copyright if
    its text is the one of the Apache License, which is there once for all of them."""
    name = crate["name"]
    expression = (crate["license"] or "").replace("/", " OR ")
    all_of = [part.strip("() ").split(" OR ") for part in expression.split(" AND ")]
    offered = {license.strip().removesuffix(" WITH LLVM-exception") for part in all_of for license in part}
    wanted = set()
    for part in all_of:
        choice = next((license for license in KNOWN if license in part), None)
        if not choice:
            sys.exit(f"{name}: unknown license {crate['license']!r}")
        wanted.add(choice)
    folder = Path(crate["manifest_path"]).parent
    files = [*filter(is_license, files_in(folder)), *(folder / file for file in MORE_FILES.get(name, []))]
    texts, holders = [], []
    for file in files:
        text = FONTS.get((name, file.name), "") + file.read_text(errors="replace").strip("\n")
        found = kinds(text)
        is_third_party = "third" in file.name.lower()
        if found == {"Apache-2.0"} or "Cargo.lock" in file.name:
            # (its own example has "[yyyy]" for the year)
            holders += re.findall(r"^\s*(Copyright (?:\(c\) )?(?!\[yyyy)[\[\dA-Z].*?)\s*$", text, re.M)
            continue
        if len(all_of) == 1 and not is_third_party:
            # (a file without a license text can name authors, so it stays)
            is_alternative = found and found <= offered or (name, file.name) in ALTERNATIVES
            if is_alternative and not found & wanted:
                continue
        texts.append(text)
    # Wayland's protocols, which the crates for it are generated from, each have their own.
    for path in sorted(folder.rglob("*.xml")):
        protocol = path.read_text(errors="replace")
        for text in re.findall(r"<copyright>(?:<!\[CDATA\[)?(.*?)(?:\]\]>)?</copyright>", protocol, re.S):
            texts.append(textwrap.dedent(text.strip("\n")).strip())
    # Some files are by somebody else, or have a license that asks to show the notice at their top.
    for path in files_in(folder):
        if path.suffix in (".rs", ".c", ".h", ".inl", ".S", ".asm", ".pl"):
            texts.extend(notices_in(path.read_text(errors="replace")))
    if name in AUTHORS_IN_SOURCES and not any(AUTHORS_IN_SOURCES[name] in text for text in texts):
        sys.exit(f"{name}: no notice of {AUTHORS_IN_SOURCES[name]} in its source files")
    for license in wanted - {"Apache-2.0"} - set().union(*map(kinds, texts)):
        if license not in STANDARD or name not in NOTICES:
            sys.exit(f"{name}: no text of {license} in {folder}. Is there one in {crate['repository']}?")
        texts.append(f"{NOTICES[name]}\n\n{STANDARD[license]}".strip())
    return wanted, texts, list(dict.fromkeys(holders))


def main():
    apache = (REPO / "vendor/xattr/LICENSE-APACHE").read_text().strip("\n")
    assert kinds(apache) == {"Apache-2.0"}
    end = "END OF TERMS AND CONDITIONS"
    apache = apache[: apache.index(end)] + end  # (after that, it says how to use it)
    users, shown = {}, {}

    def add(user, text):
        key = plain(text)
        shown.setdefault(key, text)
        if user not in users.setdefault(key, []):
            users[key].append(user)

    for crate in built_in_crates():
        user = f"{crate['name']} {crate['version']}{'' if crate['source'] else ' with our changes'}"
        wanted, texts, holders = of_crate(crate)
        if "Apache-2.0" in wanted:
            add(f"{user} ({'; '.join(holders)})" if holders else user, apache)
        for text in texts:
            add(user, text)
        if crate["name"] in MORE_TEXTS:
            add(*MORE_TEXTS[crate["name"]])
    # (the Rust standard library is in every program)
    add("the Rust standard library", apache)

    print(
        textwrap.fill(
            "Filespace, Copyright 2026 Silas Vogt, is available under the GNU General Public License,"
            " version 3. It contains the following software of others, each under the license below its"
            " name. NAME VERSION is a Rust crate, and its source code is available at"
            " https://crates.io/crates/NAME/VERSION. The ones with our changes are in the folder vendor of"
            " https://github.com/workspace-desktop/filespace.",
            100,
        )
    )
    # the texts that most crates share first
    for key in sorted(users, key=lambda key: (-len(users[key]), users[key])):
        print("\n" + "=" * 100)
        print(textwrap.fill(", ".join(users[key]), 100, break_on_hyphens=False))
        print("-" * 100 + "\n")
        print("\n".join(line.rstrip() for line in shown[key].splitlines()))


if __name__ == "__main__":
    main()
