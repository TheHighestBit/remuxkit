"""Lists the parameter names a pinned encoder library's parser takes.

Usage: python ci/encoders/names.py LIBRARY ARCHIVE
  LIBRARY  x265 or svt-av1, as ci/ffmpeg/pins.txt names it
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

SVT-AV1 keeps most of its names in tables of a name and a field. Two
names of one field are two spellings of one parameter.
"""

import argparse
import gzip
import hashlib
import re
import sys
import tarfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PINS = REPO / "ci" / "ffmpeg" / "pins.txt"
TABLES = REPO / "crates" / "remuxkit-core" / "src" / "encoder_parameters" / "tables"


def pin(library):
    """The version and SHA-256 that pins.txt gives `library`, and whether
    it pins a commit. The hash of a commit's archive is of the tar inside
    the gzip"""
    for line in PINS.read_text(encoding="utf-8").splitlines():
        fields = line.split()
        if fields[:1] == [library]:
            return fields[1], fields[-1], fields[2].startswith("git+")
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


def svt_av1_names(archive):
    """Each parameter of SVT-AV1's parser: its spellings, and the build
    setting it needs or `None`"""
    source = source_file(archive, "/Source/Lib/Globals/enc_settings.c")
    opening = r"svt_av1_enc_parse_parameter\(EbSvtAv1EncConfiguration\* config_struct,[^)]*\) \{\n#endif"
    body = re.search(opening + r"(.*?^\})", source, re.S | re.M)[1]
    compared = re.compile(r'strcmp\(name, "([^"]+)"\)|COLOR(?:_METADATA)?_OPT\("([^"]+)"')
    row = re.compile(r'\{"([^"]+)", (&config_struct->[\w.]+)\}')
    settings = []
    parameters = []
    by_field = {}
    for line in body.splitlines():
        if found := re.match(r"#\s*if(?:def)?\s+(.*)", line):
            settings.append(found[1].strip())
        elif re.match(r"#\s*endif", line):
            settings.pop()
        setting = settings[-1] if settings else None
        if found := compared.search(line):
            parameters.append(([found[1] or found[2]], setting))
        elif found := row.search(line):
            name, field = found.groups()
            if field in by_field:
                by_field[field].append(name)
            else:
                by_field[field] = [name]
                parameters.append((by_field[field], setting))
        elif line.lstrip().startswith("};"):
            by_field = {}
    return parameters


LIBRARIES = {"x265": ("libx265", x265_names), "svt-av1": ("libsvtav1", svt_av1_names)}


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("library", choices=sorted(LIBRARIES))
    parser.add_argument("archive", type=Path)
    args = parser.parse_args()

    version, sha256, of_a_commit = pin(args.library)
    archive = args.archive.read_bytes()
    found = hashlib.sha256(gzip.decompress(archive) if of_a_commit else archive).hexdigest()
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
