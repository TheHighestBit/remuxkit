"""Brings an encoder's parameter table in line with the linked ffmpeg.

Usage: python ci/encoders/extract.py HELPER [--source ARCHIVE] TABLE...
  HELPER            the bundle's remuxkit-ffmpeg-tool
  --source ARCHIVE  the pinned ffmpeg archive. With it, an entry of an
                    option for every encoder takes the default the
                    encoder's source gives it
  TABLE             a table of crates/remuxkit-core/src/encoder_parameters/
                    tables, named after its ffmpeg encoder

It writes names, kinds, ranges, defaults and named values. It never
changes a group, a state, a description, a reason or the words of a named
value. It leaves an entry of another platform as it is, and an entry of
the ffmpeg program's own, which no listing gives a kind. It prints each
entry it adds, removes or changes.

An encoder is listed by the bundle of each platform that links it. Where
the listings differ, run this on each platform and give the entry its
`platforms` by hand.

x265 and SVT-AV1 cannot list their own parameters. names.py writes each
one's names into a listing beside its table. With that listing there,
this gives the table an entry for each of the library's parameters, with
its other names. It writes no kind and no default for those: they are
read from the library's source by hand. ffmpeg's option of a name the
library takes too is left out, since the library's parameter is the one
a line sets.

A parameter the listing marks with a build setting may be missing from
the linked library. This gives the helper such a name in a run of one
small frame, and adds the parameter as absent when ffmpeg answers that
the library does not read it.
"""

import argparse
import json
import re
import subprocess
import sys
import tarfile
from pathlib import Path

# The ends ffmpeg prints for a range that runs to the limit of its type.
# A table leaves such an end out
LOWEST = {"INT_MIN", "I64_MIN", "-FLT_MAX", "-DBL_MAX"}
HIGHEST = {"INT_MAX", "UINT32_MAX", "I64_MAX", "FLT_MAX", "DBL_MAX"}
PLATFORM = {"win32": "windows", "linux": "linux", "darwin": "macos"}[sys.platform]
WHOLE_TYPES = {"int", "int64", "uint64", "unsigned"}
DECIMAL_TYPES = {"float", "double"}
# The columns that say where an option applies, such as `E..V.......`
APPLIES = r"[A-Z.]{11}"
OPTION = re.compile(rf"^  -(\S+)\s+<(\w+)>\s+{APPLIES} ?(.*)$")
NAMED_VALUE = re.compile(rf"^     (\S+)\s+(?:(-?\d+)\s+)?{APPLIES}(?: .*)?$")
RANGE = re.compile(r"\(from (\S+) to (\S+)\)")
# A help text may hold a `(default …)` of its own. ffmpeg's is the last
DEFAULT = re.compile(r".*\(default (.*)\)$")
ENTRY_KEYS = [
    "name",
    "other_names",
    "group",
    "reaches",
    "option_of",
    "type",
    "default",
    "default_says",
    "default_by_preset",
    "example",
    "off",
    "platforms",
    "state",
    "description",
    "reason",
]


def listed_options(listing):
    """The options of one section of a listing, by name, in its order"""
    options = {}
    current = None
    for line in listing.splitlines():
        if found := OPTION.match(line):
            name, ffmpeg_type, rest = found.groups()
            current = {"ffmpeg_type": ffmpeg_type, "values": []}
            if spans := RANGE.findall(rest):
                current["range"] = spans[-1]
            if default := DEFAULT.match(rest):
                current["default"] = default[1]
            options[name] = current
        elif current is not None and (found := NAMED_VALUE.match(line)):
            value = {"value": found[1]}
            if found[2] is not None:
                value["number"] = int(found[2])
            current["values"].append(value)
    return options


def section(listing, title):
    """The lines under the heading `title` up to the next heading"""
    lines = listing.splitlines()
    start = lines.index(title) + 1
    end = next(
        (at for at in range(start, len(lines)) if lines[at].endswith(" AVOptions:")),
        len(lines),
    )
    return "\n".join(lines[start:end])


def is_exact(end):
    """ffmpeg prints a large end rounded, as `2.68435e+08`. A table leaves
    such an end out too"""
    return "e+" not in end


def ends(option, number):
    """The table's `min` and `max` of a listed range"""
    low, high = option["range"]
    made = {}
    if low not in LOWEST and is_exact(low):
        made["min"] = number(low)
    if high not in HIGHEST and is_exact(high):
        made["max"] = number(high)
    return made


def type_of(option, was, for_every_encoder):
    """The table's `type` of a listed option. `was` is the entry's type so
    far. Its words are kept, and its kind where ffmpeg's type allows it.
    An entry of an option for every encoder keeps its own choice among
    the listed named values"""
    words = {value["value"]: value["says"] for value in was.get("values", []) if "says" in value}
    named = [
        {**value, **({"says": words[value["value"]]} if value["value"] in words else {})}
        for value in option["values"]
    ]
    if for_every_encoder and "values" in was:
        chosen = {value["value"] for value in was["values"]}
        named = [value for value in named if value["value"] in chosen]
    values = {"values": named} if named else {}
    ffmpeg_type = option["ffmpeg_type"]
    if ffmpeg_type in WHOLE_TYPES:
        kind = was.get("kind") if was.get("kind") in ("whole", "choice") else None
        kind = kind or ("choice" if named else "whole")
        if kind == "choice":
            return {"kind": kind, **values}
        return {"kind": kind, **ends(option, int), **values}
    if ffmpeg_type in DECIMAL_TYPES:
        return {"kind": "decimal", **ends(option, float)}
    if ffmpeg_type == "boolean":
        return {"kind": "switch"}
    if ffmpeg_type == "flags":
        return {"kind": "flags", **values}
    return {"kind": "text"}


def brought_in_line(entry, option, default):
    """`entry` with the kind, range, named values and default of `option`"""
    made = dict(entry)
    for_every_encoder = entry.get("option_of") == "every_encoder"
    made["type"] = type_of(option, entry.get("type", {}), for_every_encoder)
    made.pop("default", None)
    if default is not None:
        made["default"] = default
    known = {key: made[key] for key in ENTRY_KEYS if key in made}
    return {**known, **{key: value for key, value in made.items() if key not in known}}


def encoder_defaults(archive, encoder):
    """The defaults `encoder` gives ffmpeg's options for every encoder,
    from its source in the pinned archive"""
    defined = re.compile(rf"\bff_{encoder}_encoder\s*=\s*\{{(.*?)^\}};", re.S | re.M)
    with tarfile.open(archive) as tar:
        for member in tar:
            if not re.search(r"/libavcodec/[^/]+\.c$", member.name):
                continue
            source = tar.extractfile(member).read().decode("utf-8", "replace")
            if not (codec := defined.search(source)):
                continue
            if not (array := re.search(r"\.defaults\s*=\s*(\w+)", codec[1])):
                return {}
            body = re.search(rf"FFCodecDefault\s+{array[1]}\[\]\s*=\s*\{{(.*?)\}};", source, re.S)
            return dict(re.findall(r'\{\s*"([^"]+)"\s*,\s*"([^"]*)"\s*\}', body[1]))
    sys.exit(f"{archive} defines no ff_{encoder}_encoder")


def library_parameters(listing):
    """The parameters of a listing by names.py: each one's spellings, and
    the build setting it needs or `None`"""
    parameters = []
    for line in listing.read_text(encoding="utf-8").splitlines()[1:]:
        setting = re.search(r" \[(.+)\]$", line)
        spellings = (line[: setting.start()] if setting else line).split()
        parameters.append((spellings, setting[1] if setting else None))
    return parameters


def with_spellings(entry, spellings):
    """`entry` with every spelling but its own name as its other names"""
    made = {key: value for key, value in entry.items() if key != "other_names"}
    others = [name for name in spellings if name != entry["name"]]
    if others:
        made["other_names"] = others
    known = {key: made[key] for key in ENTRY_KEYS if key in made}
    return {**known, **{key: value for key, value in made.items() if key not in known}}


# What ffmpeg prints for a parameter that the linked library lacks. The
# last is its refusal of an x265 name that starts with `alpha`
LACKING = [
    "Unknown option: {name}.",
    "Error parsing option {name}:",
    "Alpha encoding was requested through an unsupported option",
]


def is_lacking(helper, encoder, name):
    """Whether the linked library of `encoder` does not read `name`"""
    option = {"libx265": "-x265-params", "libsvtav1": "-svtav1-params"}[encoder]
    source = ["-f", "lavfi", "-i", "testsrc2=s=128x72:r=24", "-frames:v", "1"]
    command = [str(helper), "--run-ffmpeg", "-hide_banner", "-v", "warning", *source]
    command += ["-c:v", encoder, option, f"{name}=1", "-f", "null", "-"]
    answer = subprocess.run(command, capture_output=True, text=True).stderr
    return any(line.format(name=name) in answer for line in LACKING)


def bring_in_line(table, own, for_every_encoder, defaults, library, lacks):
    """Changes `table` and returns what changed, a line each. `library` is
    the encoder's library's parameters, or `None` for a GPU encoder.
    `lacks` says whether the linked library does not read a name"""
    notes = []
    kept = []
    of_the_library = {name: spellings for spellings, _ in library or [] for name in spellings}
    own = {name: option for name, option in own.items() if name not in of_the_library}
    for entry in table["parameters"]:
        name = entry["name"]
        option_of = entry.get("option_of", "encoder")
        if PLATFORM not in entry.get("platforms", [PLATFORM]) or option_of == "program":
            kept.append(entry)
            continue
        if entry["reaches"] == "library":
            if name not in of_the_library:
                notes.append(f"removed: {name}, which the library does not take")
                continue
            made = with_spellings(entry, of_the_library[name])
            if made != entry:
                notes.append(f"changed: {name}")
            kept.append(made)
            continue
        if option_of == "every_encoder":
            if name not in for_every_encoder:
                notes.append(f"removed: {name}, which ffmpeg lists for no encoder")
                continue
            option = for_every_encoder[name]
            default = entry.get("default")
            if defaults is not None:
                default = defaults.get(name, option.get("default"))
        elif name in own:
            option = own[name]
            default = option.get("default")
        else:
            notes.append(f"removed: {name}")
            continue
        made = brought_in_line(entry, option, default)
        if made != entry:
            notes.append(f"changed: {name}")
        kept.append(made)
    have = {entry["name"] for entry in kept}
    for name, option in own.items():
        if name not in have:
            entry = {"name": name, "reaches": "ffmpeg", "state": "open"}
            kept.append(brought_in_line(entry, option, option.get("default")))
            notes.append(f"added: {name}")
    have = {name for entry in kept for name in [entry["name"], *entry.get("other_names", [])]}
    for spellings, setting in library or []:
        if spellings[0] in have:
            continue
        entry = {"name": spellings[0], "reaches": "library", "state": "open"}
        if setting and lacks(spellings[0]):
            entry["state"] = "absent"
            entry["reason"] = f"the linked {table['library']} is built without it"
        kept.append(with_spellings(entry, spellings))
        notes.append(f"added: {spellings[0]}")
    table["parameters"] = kept
    return notes


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("helper", type=Path)
    parser.add_argument("--source", type=Path)
    parser.add_argument("tables", type=Path, nargs="+")
    args = parser.parse_args()

    def listing(*asked):
        command = [str(args.helper), "--run-ffmpeg", "-hide_banner", "-h", *asked]
        return subprocess.run(command, check=True, capture_output=True, text=True).stdout

    for_every_encoder = listed_options(section(listing("full"), "AVCodecContext AVOptions:"))
    for path in args.tables:
        encoder = path.stem
        text = listing(f"encoder={encoder}")
        if not text.startswith(f"Encoder {encoder} ["):
            print(f"{encoder}: this bundle does not link it, so its table is left as it is")
            continue
        # the heading names the encoder's class, `hevc_qsv encoder` for one
        heading = next(line for line in text.splitlines() if line.endswith(" AVOptions:"))
        own = listed_options(section(text, heading))
        defaults = encoder_defaults(args.source, encoder) if args.source else None
        table = json.loads(path.read_text(encoding="utf-8"))
        names = path.with_name(f"{path.stem}.names.txt")
        library = library_parameters(names) if names.exists() else None
        lacks = lambda name: is_lacking(args.helper, encoder, name)
        notes = bring_in_line(table, own, for_every_encoder, defaults, library, lacks)
        written = json.dumps(table, indent=2, ensure_ascii=False) + "\n"
        path.write_text(written, encoding="utf-8", newline="\n")
        print(f"{encoder}: {len(notes)} entries differ")
        for note in notes:
            print(f"  {note}")


if __name__ == "__main__":
    main()
