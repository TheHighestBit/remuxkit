"""Lists the parameter names a pinned encoder library's parser takes.

Usage: python ci/encoders/names.py LIBRARY ARCHIVE
  LIBRARY  x265
  ARCHIVE  the library's pinned source archive, as build.sh keeps it in
           ci/ffmpeg/dl

The library cannot list its own parameters, so this reads them out of
the parser's source. It writes the listing beside the encoder's table.

The listing's first line is the library's name, version and SHA-256 of
ci/ffmpeg/pins.txt. The archive must have that hash. Each line after it
is one parameter: its name, then its other spellings. A parameter the
parser holds only in a build with some setting ends with that setting
in brackets.

It leaves out a name the parser can never reach. x265 strips a leading
`no` before it compares a name, so it never sees its own
`no-tskip-fast`.
"""

import argparse
import hashlib
import re
import sys
import tarfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PINS = REPO / "ci" / "ffmpeg" / "pins.txt"
TABLES = REPO / "crates" / "remuxkit-core" / "src" / "encoder_parameters" / "tables"


def pin(library):
    """The version and SHA-256 that pins.txt gives `library`"""
    for line in PINS.read_text(encoding="utf-8").splitlines():
        fields = line.split()
        if fields[:1] == [library]:
            return fields[1], fields[-1]
    sys.exit(f"{PINS} pins no {library}")


def source_file(archive, path):
    """The text of the archive's file whose path ends with `path`"""
    with tarfile.open(archive) as tar:
        for member in tar:
            if member.name.endswith(path):
                return tar.extractfile(member).read().decode("utf-8")
    sys.exit(f"{archive} holds no {path}")


def x265_names(archive):
    """Each parameter of `x265_param_parse`: its spellings, and the build
    setting it needs or `None`"""
    source = source_file(archive, "/source/common/param.cpp")
    body = re.search(r"^int x265_param_parse\(.*?^\}", source, re.S | re.M)[0]
    branch = re.compile(r'\bOPT2?\("([^"]+)"(?:,\s*"([^"]+)")?\)')
    settings = []
    parameters = []
    for line in body.splitlines():
        if found := re.match(r"#\s*if(?:def)?\s+(.*)", line):
            settings.append(found[1].strip())
        elif re.match(r"#\s*endif", line):
            settings.pop()
        for found in branch.finditer(line):
            spellings = [name for name in found.groups() if name]
            if any(name.startswith("no") for name in spellings):
                continue
            parameters.append((spellings, settings[-1] if settings else None))
    return parameters


LIBRARIES = {"x265": ("libx265", x265_names)}


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("library", choices=sorted(LIBRARIES))
    parser.add_argument("archive", type=Path)
    args = parser.parse_args()

    version, sha256 = pin(args.library)
    found = hashlib.sha256(args.archive.read_bytes()).hexdigest()
    if found != sha256:
        sys.exit(f"{args.archive} is not the pinned {args.library} {version}: its SHA-256 is {found}")

    table, names_of = LIBRARIES[args.library]
    lines = [f"{args.library} {version} {sha256}"]
    for spellings, setting in names_of(args.archive):
        lines.append(" ".join(spellings) + (f" [{setting}]" if setting else ""))
    listing = TABLES / f"{table}.names.txt"
    listing.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
    print(f"{listing}: {len(lines) - 1} parameters")


if __name__ == "__main__":
    main()
