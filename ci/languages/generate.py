"""Writes remuxkit-core's language tables from the registries pinned in
sources.txt.

Usage: python ci/languages/generate.py [--cache DIR] [--update]
  --cache DIR  keep the downloads in DIR and read them from there again
  --update     take the sources as they are now and pin them anew
"""

import argparse
import hashlib
import json
import re
import string
import textwrap
import urllib.request
from pathlib import Path

ISO_CODES = "v4.20.1"
ISO_CODES_URL = "https://salsa.debian.org/iso-codes-team/iso-codes/-/raw/{}/data/{}.json"
SOURCES = {
    "language-subtag-registry.txt": "https://www.iana.org/assignments/language-subtag-registry/language-subtag-registry",
    "iso_639-2.json": ISO_CODES_URL.format(ISO_CODES, "iso_639-2"),
    "iso_639-3.json": ISO_CODES_URL.format(ISO_CODES, "iso_639-3"),
    "iso_3166-1.json": ISO_CODES_URL.format(ISO_CODES, "iso_3166-1"),
    "isdcf-languages.json": "https://registry.isdcf.com/languages",
}
USER_AGENT = "remuxkit-language-table-generator"

HERE = Path(__file__).resolve().parent
PINS = HERE / "sources.txt"
OUT = HERE.parents[1] / "crates/remuxkit-core/src/languages"

# Picker names that differ from ISO 639-3's
NAMES = {
    "dv": "Dhivehi",
    "el": "Greek",
    "ia": "Interlingua",
    "mul": "Multiple",
    "ny": "Nyanja",
    "oc": "Occitan",
    "to": "Tonga",
    "zxx": "No language",
}


def download(name, cache):
    """The source's bytes"""
    if cache and (cache / name).exists():
        return (cache / name).read_bytes()

    request = urllib.request.Request(SOURCES[name], headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request) as response:
        data = response.read()
    if cache:
        cache.mkdir(parents=True, exist_ok=True)
        (cache / name).write_bytes(data)
    return data


def read_pins():
    pins = {}
    for line in PINS.read_text(encoding="utf-8").splitlines():
        if line and not line.startswith("#"):
            name, digest, version = line.split()
            pins[name] = (digest, version)
    return pins


def write_pins(sources):
    lines = [
        "# The sources of the committed language tables, pinned by SHA-256.",
        "# generate.py --update rewrites this file.",
    ]
    width = max(len(name) for name in sources)
    for name, (data, version) in sources.items():
        lines.append(f"{name.ljust(width)}  {hashlib.sha256(data).hexdigest()}  {version}")
    PINS.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")


def parse_registry(text):
    """The registry's records as dicts of field lists, and its File-Date"""
    blocks = text.split("\n%%\n")
    date = blocks[0].split(":", 1)[1].strip()
    records = []
    for block in blocks[1:]:
        record = {}
        key = None
        for line in block.splitlines():
            if line.startswith(" "):
                record[key][-1] += " " + line.strip()
                continue
            key, _, value = line.partition(":")
            record.setdefault(key, []).append(value.strip())
        records.append(record)
    return date, records


def expand(subtag):
    """Every code in a range such as `QM..QZ`. Only the last two characters
    vary in the registry's ranges"""
    if ".." not in subtag:
        return [subtag]

    start, end = subtag.split("..")
    letters = string.ascii_lowercase if start[-1].islower() else string.ascii_uppercase
    head = start[:-2]
    return [head + a + b for a in letters for b in letters if start <= head + a + b <= end]


def of_type(records, kind):
    return [r for r in records if r["Type"][0] == kind]


def is_variant(subtag):
    return len(subtag) >= 5 or (len(subtag) == 4 and subtag[0].isdigit())


def subtag_count(tag):
    return tag.count("-") + 1


def languages_table(iso639_2, iso639_3):
    """The picker's table: every ISO 639-2 language and every ISO 639-1 one"""
    by_alpha_3 = {e["alpha_3"]: e for e in iso639_3}

    def name_of(tag, alpha_3, fallback):
        if tag in NAMES:
            return NAMES[tag]
        name = by_alpha_3.get(alpha_3, {}).get("name") or fallback.split(";")[0].strip()
        return name.replace(" (macrolanguage)", "")

    rows = []
    for e in iso639_2:
        if "-" in e["alpha_3"]:
            continue
        tag = e.get("alpha_2") or e["alpha_3"]
        rows.append(
            {
                "tag": tag,
                "name": name_of(tag, e["alpha_3"], e["name"]),
                "iso2": e.get("bibliographic") or e["alpha_3"],
                "iso3": e["alpha_3"],
            }
        )

    tags = {r["tag"] for r in rows}
    for e in iso639_3:
        if e.get("alpha_2") and e["alpha_2"] not in tags:
            rows.append(
                {
                    "tag": e["alpha_2"],
                    "name": name_of(e["alpha_2"], e["alpha_3"], e["name"]),
                    "iso2": "",
                    "iso3": e["alpha_3"],
                }
            )

    rows.sort(key=lambda r: (r["tag"] != "und", r["name"]))
    return rows


def replacements(records, isdcf, accepted_language):
    """Patterns and the tags that replace them, the most specific first"""
    extlangs = {(r["Prefix"][0], r["Subtag"][0]) for r in of_type(records, "extlang")}
    tagged = []
    for r in of_type(records, "redundant"):
        if "Preferred-Value" not in r:
            continue
        # remuxkit replaces `zh-yue` by `yue` from the extlang table
        tag = r["Tag"][0].split("-")
        if tuple(tag[:2]) in extlangs and r["Preferred-Value"][0] == "-".join(tag[1:]):
            continue
        tagged.append((r["Tag"][0], r["Preferred-Value"][0]))

    # The preferred variant replaces every variant of the prefix
    for r in of_type(records, "variant"):
        if "Preferred-Value" in r:
            for prefix in r.get("Prefix", []):
                base = prefix.split("-")
                kept = [s for s in base if not is_variant(s)]
                tagged.append(("-".join(base + r["Subtag"]), "-".join(kept + r["Preferred-Value"])))
    tagged.sort(key=lambda p: (-subtag_count(p[0]), p[0].lower()))

    languages = sorted(
        (r["Subtag"][0], r["Preferred-Value"][0])
        for r in of_type(records, "language")
        if "Preferred-Value" in r and accepted_language(r["Subtag"][0])
    )

    # The ISDCF's codes in ISO 639-2's range for local use
    local = sorted(
        (e["dcncTag"].lower(), e["rfc5646Tag"])
        for e in isdcf
        if re.fullmatch(r"Q[A-T][A-Z]", e.get("dcncTag") or "") and e.get("rfc5646Tag")
    )

    return tagged + languages + local


def derive(registry, iso639_2, iso639_3, iso3166_1, isdcf):
    """The tables both files hold"""
    _, records = registry
    table = languages_table(iso639_2, iso639_3)

    local_use = None
    languages = set()
    for r in of_type(records, "language"):
        subtag = r["Subtag"][0]
        if ".." in subtag:
            local_use = tuple(subtag.split(".."))
        if len(subtag) != 2:
            languages.update(expand(subtag))
    for e in iso639_2:
        if "-" not in e["alpha_3"]:
            languages.update([e["alpha_3"], e.get("bibliographic", e["alpha_3"])])
    languages.update(e["alpha_3"] for e in iso639_3)

    two_letter = {r["tag"] for r in table if len(r["tag"]) == 2}

    def accepted_language(code):
        return code in languages if len(code) == 3 else code in two_letter

    regions = set()
    region_numbers = {}
    region_replacements = []
    for r in of_type(records, "region"):
        subtag = r["Subtag"][0]
        if subtag.isdigit():
            region_numbers[subtag] = ""
        else:
            regions.update(expand(subtag))
        if "Preferred-Value" in r:
            region_replacements.append((subtag, r["Preferred-Value"][0]))
    for e in iso3166_1:
        regions.add(e["alpha_2"])
        region_numbers[e["numeric"]] = e["alpha_2"]

    scripts = set()
    for r in of_type(records, "script"):
        scripts.update(expand(r["Subtag"][0]))

    grandfathered = (
        (r["Tag"][0], r.get("Preferred-Value", [""])[0]) for r in of_type(records, "grandfathered")
    )
    return {
        "table": table,
        "languages": sorted(languages),
        "local_use": local_use,
        "extlangs": sorted((r["Subtag"][0], r["Prefix"][0]) for r in of_type(records, "extlang")),
        "scripts": sorted(scripts),
        "regions": sorted(regions),
        "region_numbers": sorted(region_numbers.items()),
        "variants": sorted(r["Subtag"][0].lower() for r in of_type(records, "variant")),
        "grandfathered": sorted(grandfathered, key=lambda p: p[0].lower()),
        "replacements": replacements(records, isdcf["data"], accepted_language),
        "region_replacements": sorted(region_replacements),
    }


def rust_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def packed(items, width=100):
    """The items as lines of at most `width` characters"""
    lines = [""]
    for item in items:
        if lines[-1] and len(lines[-1]) + len(item) + 2 > width:
            lines.append("")
        lines[-1] += f" {item}," if lines[-1] else f"    {item},"
    return lines


def pairs(items):
    return packed([f"({rust_str(a)}, {rust_str(b)})" for a, b in items])


def strings(items):
    return packed([rust_str(s) for s in items])


def subtags(tag):
    """`tag` as a Subtags constructor. Each subtag is in its canonical case"""
    parts = tag.split("-")
    out = f"Subtags::of({rust_str(parts[0].lower())})"
    variants = []
    for part in parts[1:]:
        if len(part) == 4 and part.isalpha():
            out += f".script({rust_str(part.title())})"
        elif len(part) == 2 or (len(part) == 3 and part.isdigit()):
            out += f".region({rust_str(part.upper())})"
        else:
            variants.append(rust_str(part.lower()))
    if variants:
        out += f".variants(&[{', '.join(variants)}])"
    return out


def array(doc, name, kind, lines):
    """A `pub const` array the formatter leaves alone"""
    return [*doc, "#[rustfmt::skip]", f"pub const {name}: &[{kind}] = &[", *lines, "];", ""]


def write_table(data, header):
    rows = [
        f"    Language {{ tag: {rust_str(r['tag'])}, name: {rust_str(r['name'])}, "
        f"iso2: {rust_str(r['iso2'])}, iso3: {rust_str(r['iso3'])} }},"
        for r in data["table"]
    ]
    lines = [
        *header,
        "",
        "use super::Language;",
        "",
        *array(
            [
                "/// Every ISO 639-2 language and every ISO 639-1 one, `und` first and the",
                "/// rest by name. The range for local use is left out",
            ],
            "ALL",
            "Language",
            rows,
        ),
    ]
    (OUT / "table.rs").write_text("\n".join(lines), encoding="utf-8", newline="\n")


def write_registry(data, header):
    start, end = data["local_use"]
    replacements = packed(f"({subtags(a)}, {subtags(b)})" for a, b in data["replacements"])
    lines = [
        *header,
        "",
        "use super::tag::Subtags;",
        "",
        *array(
            ["/// Every three-letter ISO 639 code, sorted. The range for local use is in it"],
            "LANGUAGES",
            "&str",
            strings(data["languages"]),
        ),
        "/// ISO 639-2's range for local use",
        f"pub const LOCAL_USE: (&str, &str) = ({rust_str(start)}, {rust_str(end)});",
        "",
        *array(
            ["/// Extended language subtags with the primary language subtag each needs,", "/// sorted"],
            "EXTLANGS",
            "(&str, &str)",
            pairs(data["extlangs"]),
        ),
        *array(["/// ISO 15924 scripts in title case, sorted"], "SCRIPTS", "&str", strings(data["scripts"])),
        *array(
            [
                "/// Every two-letter region, sorted. Beside ISO 3166-1's codes these are the",
                "/// private-use codes and the IANA registry's own",
            ],
            "REGIONS",
            "&str",
            strings(data["regions"]),
        ),
        *array(
            [
                "/// UN M.49 regions, sorted. A country's number maps to its alpha-2 code.",
                '/// Any other number maps to ""',
            ],
            "REGION_NUMBERS",
            "(&str, &str)",
            pairs(data["region_numbers"]),
        ),
        *array(["/// Registered variants, sorted"], "VARIANTS", "&str", strings(data["variants"])),
        *array(
            [
                "/// Grandfathered tags as the registry spells them, with their preferred",
                '/// values. A tag without one has ""',
            ],
            "GRANDFATHERED",
            "(&str, &str)",
            pairs(data["grandfathered"]),
        ),
        *array(
            [
                "/// Patterns and the subtags that replace them, in the order they apply. A",
                "/// pattern matches a tag that has every subtag the pattern has",
            ],
            "REPLACEMENTS",
            "(Subtags, Subtags)",
            replacements,
        ),
        *array(
            ["/// Deprecated regions and the regions that replace them"],
            "REGION_REPLACEMENTS",
            "(&str, &str)",
            pairs(data["region_replacements"]),
        ),
    ]
    (OUT / "subtag_registry.rs").write_text("\n".join(lines).rstrip("\n") + "\n", encoding="utf-8", newline="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--update", action="store_true")
    args = parser.parse_args()

    raw = {name: download(name, args.cache) for name in SOURCES}
    if not args.update:
        for name, (digest, _) in read_pins().items():
            if hashlib.sha256(raw[name]).hexdigest() != digest:
                raise SystemExit(f"{name} is not the pinned one. --update takes it as it is now")

    text = {name: data.decode("utf-8-sig") for name, data in raw.items()}
    registry = parse_registry(text["language-subtag-registry.txt"])
    isdcf = json.loads(text["isdcf-languages.json"])
    data = derive(
        registry,
        json.loads(text["iso_639-2.json"])["639-2"],
        json.loads(text["iso_639-3.json"])["639-3"],
        json.loads(text["iso_3166-1.json"])["3166-1"],
        isdcf,
    )

    date, isdcf_date = registry[0], isdcf["lastModified"][:10]
    versions = {
        "language-subtag-registry.txt": date,
        "iso_639-2.json": ISO_CODES,
        "iso_639-3.json": ISO_CODES,
        "iso_3166-1.json": ISO_CODES,
        "isdcf-languages.json": isdcf_date,
    }
    if args.update:
        write_pins({name: (raw[name], versions[name]) for name in SOURCES})

    header = [
        "// " + line
        for line in textwrap.wrap(
            f"Written by ci/languages/generate.py from the IANA Language Subtag Registry of {date}, "
            f"iso-codes {ISO_CODES} and the ISDCF language registry of {isdcf_date}. Do not edit.",
            76,
        )
    ]
    write_table(data, header)
    write_registry(data, header)
    print(f"{len(data['table'])} languages in the picker, {len(data['languages'])} three-letter codes")


if __name__ == "__main__":
    main()
