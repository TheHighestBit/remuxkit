"""Steps of build.sh that read objects, libraries and listings.

Usage: python bundle.py <step> ...   (python bundle.py <step> --help)
"""
import argparse
import collections
import json
import os
import re
import shutil
import struct
import subprocess
import sys

IDENTIFIER = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")

IMAGE_SCN_LNK_COMDAT = 0x1000
IMAGE_SYM_CLASS_EXTERNAL = 2
IMAGE_SYM_CLASS_STATIC = 3
IMAGE_COMDAT_SELECT_NODUPLICATES = 1

# Symbol kinds of nm -P
NM_UNDEFINED = {"U", "w", "v"}
NM_WEAK = {"W", "V"}
NM_UNIQUE = {"u"}

PLATFORMS = ("windows", "linux", "macos")


def run_text(command):
    return subprocess.run(command, check=True, capture_output=True, text=True, errors="replace").stdout


def coff_definitions(path):
    """The external symbols a COFF object defines, as (clashing, pick-any).

    Clashing symbols are definitions in a plain section, definitions in a
    COMDAT section that allows no duplicates, and common symbols. MSVC emits
    a global without an initializer as a common symbol. The linker would
    merge it with another copy instead of failing. Pick-any COMDATs keep one
    copy and never clash. The UCRT's inline stdio functions, which every
    object defines, are pick-any COMDATs.
    """
    with open(path, "rb") as f:
        data = f.read()
    sig1, sig2 = struct.unpack_from("<HH", data, 0)
    if sig1 == 0 and sig2 == 0xFFFF:
        # ANON_OBJECT_HEADER_BIGOBJ
        nsec, symptr, nsym = struct.unpack_from("<III", data, 44)
        sechdr, symsize = 56, 20

        def section_number(off):
            return struct.unpack_from("<i", data, off + 12)[0]
    else:
        _machine, nsec, _ts, symptr, nsym, optsize, _ch = struct.unpack_from("<HHIIIHH", data, 0)
        sechdr, symsize = 20 + optsize, 18

        def section_number(off):
            # Section numbers are unsigned up to 0xFEFF. 0xFFFF and 0xFFFE
            # stand for -1 and -2
            n = struct.unpack_from("<H", data, off + 12)[0]
            return n - 0x10000 if n >= 0xFF00 else n

    def records():
        """Each symbol record as (offset, section number, storage class,
        number of aux records)."""
        i = 0
        while i < nsym:
            off = symptr + i * symsize
            sclass, naux = struct.unpack_from("<BB", data, off + symsize - 2)
            yield off, section_number(off), sclass, naux
            i += 1 + naux

    comdat = set()
    for i in range(nsec):
        (chars,) = struct.unpack_from("<I", data, sechdr + 40 * i + 36)
        if chars & IMAGE_SCN_LNK_COMDAT:
            comdat.add(i + 1)
    strtab = symptr + nsym * symsize

    # A COMDAT section's selection is in the aux record of its section symbol
    selection = {}
    for off, secnum, sclass, naux in records():
        if sclass == IMAGE_SYM_CLASS_STATIC and naux >= 1 and secnum in comdat and secnum not in selection:
            selection[secnum] = data[off + symsize + 14]

    clashing, pick_any = [], []
    for off, secnum, sclass, _naux in records():
        if sclass != IMAGE_SYM_CLASS_EXTERNAL:
            continue
        raw = data[off:off + 8]
        if raw[:4] == b"\0\0\0\0":
            (soff,) = struct.unpack_from("<I", raw, 4)
            end = data.index(b"\0", strtab + soff)
            name = data[strtab + soff:end].decode("latin-1")
        else:
            name = raw.rstrip(b"\0").decode("latin-1")
        (value,) = struct.unpack_from("<I", data, off + 8)
        if secnum == 0 and value != 0:
            clashing.append(name)
        elif secnum > 0 and (secnum not in comdat or selection.get(secnum) == IMAGE_COMDAT_SELECT_NODUPLICATES):
            clashing.append(name)
        elif secnum > 0:
            pick_any.append(name)
    return clashing, pick_any


def nm_definitions(path, mach_o):
    """The external symbols an ELF or Mach-O object defines, as (clashing, weak).

    A weak definition is the ELF counterpart of a pick-any COMDAT. Mach-O's
    nm -P shows weak definitions as plain ones.
    """
    clashing, weak = [], []
    for line in run_text(["nm", "-g", "-P", path]).splitlines():
        fields = line.split()
        if len(fields) < 2:
            continue
        name, kind = fields[0], fields[1]
        # Mach-O names carry a leading underscore
        if mach_o and name.startswith("_"):
            name = name[1:]
        if kind in NM_WEAK:
            weak.append(name)
        elif kind not in NM_UNDEFINED:
            clashing.append(name)
    return clashing, weak


def object_symbols(path):
    """The C identifiers an object defines, as (clashing, pick-any) sets."""
    with open(path, "rb") as f:
        head = f.read(4)
    # An AMD64 COFF object, or a bigobj, whose first two bytes are 0
    if head[:2] in (b"\x64\x86", b"\x00\x00"):
        clashing, pick_any = coff_definitions(path)
    elif head == b"\x7fELF":
        clashing, pick_any = nm_definitions(path, mach_o=False)
    elif head == b"\xcf\xfa\xed\xfe":
        clashing, pick_any = nm_definitions(path, mach_o=True)
    else:
        raise SystemExit(f"{path}: not a COFF, ELF or Mach-O object")
    return ({n for n in clashing if IDENTIFIER.match(n)},
            {n for n in pick_any if IDENTIFIER.match(n)})


def clashing_definitions(path):
    """The C identifiers an object defines that clash when defined twice."""
    clashing, _pick_any = object_symbols(path)
    return sorted(clashing)


def rename_header(args):
    """Writes the #defines that give ffprobe's copy its own names."""
    names = set()
    for obj in args.objects:
        names.update(clashing_definitions(obj))
    # The wrapper renames main after cmdutils.h's "#undef main"
    names.discard("main")
    lines = [
        "/* Generated by ci/ffmpeg/bundle.py from the globals that "
        + ", ".join(os.path.basename(o) for o in args.objects)
        + " define. */",
        "#ifndef REMUXKIT_FFPROBE_RENAME_H",
        "#define REMUXKIT_FFPROBE_RENAME_H",
    ]
    lines += [f"#define {n} ffprobe_{n}" for n in sorted(names)]
    lines += ["#endif", ""]
    with open(args.out, "w", newline="\n") as f:
        f.write("\n".join(lines))
    print(f"renamed {len(names)} globals of ffprobe's copy")


# The UCRT's inline functions, which MSVC emits as pick-any COMDATs in
# every object that calls them
CRT_INLINE = re.compile(r"^(_?v?(s|sn|f)?w?printf(_s)?(_l)?|_?v?(s|f)?w?scanf(_s)?(_l)?"
                        r"|__local_stdio_(printf|scanf)_options|time|localtime|gmtime|mktime|difftime|ctime)$")


def check_archive(args):
    """Stops when the fftools archive's members are wrong.

    That is when two members define one global, when main or wmain is
    defined, or when a required entry point is missing.
    """
    where = {}
    for obj in args.objects:
        for name in clashing_definitions(obj):
            where.setdefault(name, []).append(obj)
    problems = [f"{n} is defined in {' and '.join(objs)}" for n, objs in sorted(where.items()) if len(objs) > 1]
    for main in ("main", "wmain"):
        if main in where:
            problems.append(f"{main} is defined in {where[main][0]}")
    for entry in args.entries:
        if entry not in where:
            problems.append(f"{entry} is not defined")
    # The rename header renames only clashing definitions. A pick-any one in
    # ffprobe's copy, such as a non-static inline function, would keep its
    # name and be merged with ffmpeg's copy without a word.
    for obj in args.renamed:
        _clashing, pick_any = object_symbols(obj)
        for name in sorted(pick_any):
            if not CRT_INLINE.match(name):
                problems.append(f"{obj} defines {name} as a pick-any COMDAT, which the renames miss")
    if problems:
        raise SystemExit("the fftools archive is wrong:\n  " + "\n  ".join(problems))
    print(f"{len(args.objects)} members, {len(where)} globals, each defined once")


# Default libraries and runtime tags that belong to the other C runtime, or
# to a debug runtime
FOREIGN_RUNTIME = {
    "md": {
        "defaultlib": {"libcmt", "libcmtd", "libcpmt", "libcpmtd", "libucrt", "libucrtd",
                       "libvcruntime", "libvcruntimed", "msvcrtd", "msvcprtd", "ucrtd", "vcruntimed"},
        "runtime": "md_dynamicrelease",
    },
    "mt": {
        "defaultlib": {"msvcrt", "msvcrtd", "msvcprt", "msvcprtd", "ucrt", "ucrtd",
                       "vcruntime", "vcruntimed", "libcmtd", "libcpmtd", "libucrtd", "libvcruntimed"},
        "runtime": "mt_staticrelease",
    },
}


def check_msvc_libs(args):
    """Stops when a library asks for another C runtime or holds LTCG objects.

    Two C runtimes in one process lose ffprobe's output. link.exe only warns
    about them (LNK4098). An LTCG (/GL) object is compiled at link time, by
    the linker that links remuxkit.
    """
    rule = FOREIGN_RUNTIME[args.crt]
    problems = []
    for lib in args.libs:
        foreign = collections.Counter()
        for token in run_text([args.dumpbin, "-nologo", "-directives", lib]).split():
            t = token.replace('"', "").lower()
            if t.startswith("/defaultlib:"):
                name = t[len("/defaultlib:"):]
                name = name[:-4] if name.endswith(".lib") else name
                if name in rule["defaultlib"]:
                    foreign[t] += 1
            elif t.startswith("/failifmismatch:runtimelibrary="):
                if t.split("=", 1)[1] != rule["runtime"]:
                    foreign[t] += 1
        if foreign:
            problems.append(f"{os.path.basename(lib)}: " + ", ".join(f"{k} ({v})" for k, v in sorted(foreign.items())))
        # An LTCG member shows as an anonymous object. Its directives are
        # not readable before link time, so this also covers its C runtime.
        headers = run_text([args.dumpbin, "-nologo", "-headers", lib])
        ltcg = headers.upper().count("ANON OBJECT HEADER VALUES")
        if ltcg:
            problems.append(f"{os.path.basename(lib)}: {ltcg} LTCG objects")
    if problems:
        raise SystemExit(f"libraries that do not fit a /{args.crt.upper()} bundle:\n  " + "\n  ".join(problems))
    print(f"{len(args.libs)} libraries, all /{args.crt.upper()}, no LTCG objects")


# DLLs of the Visual C++ runtime and its redistributable libraries
VC_RUNTIME_DLL = re.compile(r"^(vcruntime|msvcp|vcomp|concrt|ucrtbase|api-ms-win-crt-)", re.IGNORECASE)


# The shared libraries a Linux program may need: glibc's own, the loader,
# and libgcc_s, which Rust's unwinder needs in any case
GLIBC_LIBRARY = re.compile(r"^(libc|libm|libmvec|libdl|libpthread|librt|libutil|libgcc_s)\.so\.\d+$"
                           r"|^ld-linux-x86-64\.so\.2$")

# The line readelf prints before each archive member
READELF_MEMBER = re.compile(r"^File: \S+\((\S+)\)$")


def macos_minos(path):
    """The deployment target of each Mach-O in a file, as (member, minos) pairs.

    The pairs are in order, with None for a member that names none. An
    archive can hold several members of one name, as x265's three bit
    depths do.
    """
    found, command = [], None
    for line in run_text(["otool", "-l", path]).splitlines():
        m = re.match(r"^\S.*\((\S+)\):$", line) or re.match(r"^(\S+):$", line)
        if m:
            found.append([m.group(1), None])
            continue
        fields = line.split()
        if fields[:1] == ["cmd"]:
            command = fields[1]
        elif found and command == "LC_BUILD_VERSION" and fields[:1] == ["minos"]:
            found[-1][1] = fields[1]
        elif found and command == "LC_VERSION_MIN_MACOSX" and fields[:1] == ["version"]:
            found[-1][1] = fields[1]
    return [tuple(f) for f in found]


def strong_definitions(lib, mach_o):
    """The strong external symbols an archive defines, from nm.

    Weak and GNU unique ones, such as C++ template statics, keep one copy
    at link time and are left out. Mach-O's nm -P shows weak definitions as
    plain ones, so for Mach-O it reads nm -m, which marks weak definitions.
    """
    names = set()
    if mach_o:
        for line in run_text(["nm", "-g", "-m", "--defined-only", lib]).splitlines():
            if line.strip() and not line.endswith(":") and "weak" not in line:
                names.add(line.split()[-1])
    else:
        for line in run_text(["nm", "-g", "-P", "--defined-only", lib]).splitlines():
            fields = line.split()
            if len(fields) >= 2 and not line.endswith(":") and fields[1] not in NM_UNDEFINED | NM_WEAK | NM_UNIQUE:
                names.add(fields[0])
    return names


# ffmpeg compiles some shared code, such as libavutil/vulkan.c, into several
# of its libraries on purpose. Those copies are the same code
FFMPEG_LIBRARY = re.compile(r"^lib(av|sw)\w+\.a$")


def defined_twice(libs, mach_o):
    """Problem lines for symbols that two archives define.

    A link takes such a symbol from whichever archive comes first.
    """
    owner, problems = {}, []
    for lib in libs:
        for name in sorted(strong_definitions(lib, mach_o)):
            first = owner.setdefault(name, lib)
            if first != lib and not (FFMPEG_LIBRARY.match(os.path.basename(first))
                                     and FFMPEG_LIBRARY.match(os.path.basename(lib))):
                problems.append(f"{name} is defined in {os.path.basename(first)} and {os.path.basename(lib)}")
    return problems


def check_imports(args):
    """Stops when the helper needs a shared library that is not the system's.

    The binaries must run on a clean system.
    On Windows the system's libraries are kernel32 and those link.txt names.
    A /MD bundle may also import the Visual C++ runtime. check-msvc-libs reads
    directives only, so an import library such as OpenMP's vcomp passes it.
    On Linux the system's libraries are glibc's, up to --glibc-floor when it
    is given. The helper must also have no text relocations.
    On macOS they are /usr/lib and the system frameworks. The helper's
    deployment target must be the bundle's.
    """
    name = os.path.basename(args.program)
    problems = []
    if args.platform == "windows":
        out = run_text([args.dumpbin, "-nologo", "-dependents", args.program])
        needed = [line.strip() for line in out.splitlines() if re.match(r"^\s+\S+\.dll\s*$", line, re.IGNORECASE)]
        allowed = {"kernel32.dll"}
        with open(args.link_txt) as f:
            for line in f:
                kind, _, value = line.strip().partition("=")
                if kind == "dylib":
                    allowed.add(value.lower() + ".dll")
        problems += [f"imports {d}" for d in needed if d.lower() not in allowed
                     and not (args.crt == "md" and VC_RUNTIME_DLL.match(d))]
    elif args.platform == "linux":
        dynamic = run_text([args.readelf, "-dW", args.program])
        needed = re.findall(r"\(NEEDED\)\s+Shared library: \[([^\]]+)\]", dynamic)
        problems += [f"needs {lib}" for lib in needed if not GLIBC_LIBRARY.match(lib)]
        # The newest glibc version a symbol needs, leaving out weak ones,
        # which the program does without on an older glibc
        versions = run_text([args.readelf, "-VW", args.program])
        strong = [tuple(int(p) for p in v.split("."))
                  for v, flags in re.findall(r"Name: GLIBC_([0-9.]+)\s+Flags: (\S+)", versions)
                  if flags != "WEAK"]
        floor = tuple(int(p) for p in args.glibc_floor.split(".")) if args.glibc_floor else None
        if floor and strong and max(strong) > floor:
            problems.append("needs glibc " + ".".join(map(str, max(strong))))
        # A text relocation, which GNU ld allows with a warning and rust-lld refuses
        if re.search(r"\(TEXTREL\)|\(FLAGS\).*TEXTREL", dynamic):
            problems.append("has text relocations")
    else:
        out = run_text(["otool", "-L", args.program])
        needed = [line.split()[0] for line in out.splitlines()[1:] if line.strip()]
        problems += [f"loads {lib}" for lib in needed
                     if not lib.startswith(("/usr/lib/", "/System/Library/Frameworks/"))]
        minos = {v for _m, v in macos_minos(args.program)}
        if minos != {args.minos}:
            problems.append(f"has deployment target {', '.join(sorted(str(v) for v in minos)) or 'none'}")
    if not needed:
        problems.append("lists no shared library at all")
    if problems:
        raise SystemExit(f"{name}: " + "; ".join(problems))
    print(f"{name} needs {', '.join(needed)}")


def members_line(lib, members):
    """One problem line for an archive's members, at most five named."""
    names = sorted(members)
    return (f"{os.path.basename(lib)}: " + ", ".join(names[:5])
            + (f" and {len(names) - 5} more" if len(names) > 5 else ""))


def check_linux_libs(args):
    """Stops when an archive does not fit the PIE that rustc links.

    It stops on code that is not position-independent. That is a 32-bit
    absolute relocation outside debug sections, or a 64-bit one in code or
    read-only data. Debug sections use 32-bit ones in PIC code too. A 64-bit
    one in code would need a text relocation.
    It also stops on GCC LTO objects and on calls to glibc's *_finite
    functions. glibc 2.31 and later keep those for old programs only.
    It also stops on a symbol that two archives define.
    """
    problems = []
    for lib in args.libs:
        member, section, absolute = None, None, set()
        for line in run_text([args.readelf, "-rW", lib]).splitlines():
            m = READELF_MEMBER.match(line)
            if m:
                member = m.group(1)
                continue
            m = re.match(r"^Relocation section '\.rela([^']*)'", line)
            if m:
                section = m.group(1)
                continue
            fields = line.split()
            if len(fields) < 3 or section is None or section.startswith(".debug"):
                continue
            if fields[2] in ("R_X86_64_32", "R_X86_64_32S") or (
                    fields[2] == "R_X86_64_64" and section.startswith((".text", ".rodata"))):
                absolute.add(member)
        if absolute:
            problems.append("non-PIC code in " + members_line(lib, absolute))
        member, lto = None, set()
        for line in run_text([args.readelf, "-SW", lib]).splitlines():
            m = READELF_MEMBER.match(line)
            if m:
                member = m.group(1)
            elif ".gnu.lto_" in line:
                lto.add(member)
        if lto:
            problems.append("LTO objects in " + members_line(lib, lto))
        finite = {f[1] for f in (line.split() for line in run_text(["nm", "-u", lib]).splitlines())
                  if len(f) >= 2 and f[1].endswith("_finite")}
        if finite:
            problems.append("glibc *_finite calls in " + members_line(lib, finite))
    problems += defined_twice(args.libs, mach_o=False)
    if problems:
        raise SystemExit("archives that do not fit a PIE link:\n  " + "\n  ".join(problems))
    print(f"{len(args.libs)} archives: position-independent, no LTO objects or *_finite calls, "
          "no symbol defined twice")


def check_macos_libs(args):
    """Stops when an archive member targets another macOS than the bundle.

    A member that names no deployment target stops it too, and so does a
    symbol that two archives define.
    """
    problems = []
    for lib in args.libs:
        minos = macos_minos(lib)
        wrong = {f"{m} ({v})" for m, v in minos if v != args.minos}
        if not minos:
            problems.append(f"{os.path.basename(lib)}: no deployment target read")
        elif wrong:
            problems.append("another deployment target in " + members_line(lib, wrong))
    problems += defined_twice(args.libs, mach_o=True)
    if problems:
        raise SystemExit(f"archives that do not fit a macOS {args.minos} link:\n  " + "\n  ".join(problems))
    print(f"{len(args.libs)} archives: every member for macOS {args.minos}, no symbol defined twice")


def check_paths(args):
    """Stops when a file holds a path of the build machine.

    Such a path is the build tree or the user's home, which __FILE__ would
    put in assertion messages. With --warn it only reports them.
    """
    found = []
    for path in args.files:
        with open(path, "rb") as f:
            data = f.read()
        for text in args.forbid:
            # Both slash directions. With --warn, which only Windows passes,
            # any case too
            for variant in {text, text.replace("/", "\\")}:
                pattern = re.compile(re.escape(variant.encode("utf-8")), re.IGNORECASE if args.warn else 0)
                n = len(pattern.findall(data))
                if n:
                    found.append(f"{os.path.basename(path)}: {variant} ({n})")
    if found and not args.warn:
        raise SystemExit("build paths in the bundle:\n  " + "\n  ".join(found))
    for line in found:
        print(f"warning: build path in {line}")
    if not found:
        print(f"{len(args.files)} files, no build path")


# Libraries that Rust's own link brings, which link.txt leaves out
RUST_LINKS_ITSELF = {"gcc", "gcc_s"}

# glibc 2.34 and later moved these into libc. They keep only an empty
# archive, so a system has libpthread.a but no libpthread.so
GLIBC_MERGED = {"pthread", "dl", "rt", "util"}


def extralibs_tokens(platform, name, value):
    """The libraries and frameworks of one EXTRALIBS line, as (kind, name)."""
    tokens, i = value.split(), 0
    while i < len(tokens):
        token = tokens[i]
        i += 1
        if platform == "windows":
            if token.lower().startswith("-libpath:"):
                continue
            if token.lower().endswith(".lib"):
                yield "lib", token[:-4]
                continue
        else:
            if token.startswith("-L"):
                continue
            if token == "-pthread":
                yield "lib", "pthread"
                continue
            if token == "-framework" and i < len(tokens):
                yield "framework", tokens[i]
                i += 1
                continue
            if token.startswith("-l") and len(token) > 2:
                yield "lib", token[2:]
                continue
        raise SystemExit(f"EXTRALIBS-{name}: no rule for {token}")


def link_txt(args):
    """Writes link.txt from config.mak's EXTRALIBS lines.

    A library found in the bundle becomes static=NAME. So does one found in
    the prefix, which is then copied into the bundle. A library found in the
    system's library folders becomes dylib=NAME, as does one of glibc's
    merged libraries found as an archive. Those folders are LIB on
    Windows, the compiler's search folders on Linux and the SDK on macOS.
    Any other library stops the build.
    link.txt names no search folder of the build machine.
    """
    if args.platform == "windows":
        static_name, system_names = "{}.lib", ["{}.lib"]
        system_dirs = [d for d in os.environ.get("LIB", "").split(os.pathsep) if d]
        if not system_dirs:
            raise SystemExit("LIB names no library folders; run inside Visual Studio's build environment")
    else:
        static_name, system_names = "lib{}.a", ["lib{}.so", "lib{}.tbd", "lib{}.dylib"]
        system_dirs = args.system_dirs
    values = {}
    with open(args.config_mak) as f:
        for line in f:
            m = re.match(r"^EXTRALIBS(?:-(\w+))?=(.*)$", line.rstrip("\n"))
            if m:
                values[m.group(1)] = m.group(2)

    # The EXTRALIBS lines the binaries need, in link order. None is the
    # plain EXTRALIBS line
    extralibs = [lib for lib in args.libs if lib != "fftools"] + ["ffmpeg", "ffprobe", None]
    static, dylib, frameworks = [], [], []
    for name in extralibs:
        for kind, lib in extralibs_tokens(args.platform, name, values.get(name, "")):
            archive = static_name.format(lib)
            if kind == "framework":
                if lib not in frameworks:
                    frameworks.append(lib)
            elif args.platform == "linux" and lib in RUST_LINKS_ITSELF:
                continue
            elif os.path.exists(os.path.join(args.bundle_lib, archive)):
                static.append(lib)
            elif os.path.exists(os.path.join(args.prefix_lib, archive)):
                shutil.copy2(os.path.join(args.prefix_lib, archive), args.bundle_lib)
                static.append(lib)
            elif any(os.path.exists(os.path.join(d, n.format(lib))) for d in system_dirs
                     for n in system_names + (["lib{}.a"] if lib in GLIBC_MERGED else [])):
                if lib not in dylib:
                    dylib.append(lib)
            else:
                raise SystemExit(f"{lib} is neither in the prefix nor a system library")
    # Each external static library once, at its last place, which suits
    # linkers that read archives in one pass
    external = [lib for i, lib in enumerate(static) if lib not in static[i + 1:] and lib not in args.libs]

    lines = ["# Generated by ci/ffmpeg/build.sh from ffbuild/config.mak.",
             "# search= is relative to the bundle's root.",
             "search=lib"]
    lines += [f"static={lib}" for lib in args.libs + external]
    lines += [f"dylib={lib}" for lib in dylib]
    lines += [f"framework={f}" for f in frameworks]
    with open(args.out, "w", newline="\n") as f:
        f.write("\n".join(lines) + "\n")
    print(f"link.txt: {len(args.libs) + len(external)} static, {len(dylib)} system libraries"
          + (f", {len(frameworks)} frameworks" if frameworks else ""))


# Lower-case phrases that mark a BSD, MIT, ISC, zlib or IJG notice
PERMISSIVE_PHRASES = [
    "permission is hereby granted",
    "redistribution and use in source and binary forms",
    "permission to use, copy, modify",
    "independent jpeg group",
    "this software is provided 'as-is'",
]


def leading_comments(text):
    """The comment blocks at the top of a C, C++ or assembly file."""
    blocks, lines, i = [], text.splitlines(), 0
    # A licence notice sits in the first few blocks
    while i < len(lines) and len(blocks) < 8:
        line = lines[i].strip()
        if not line:
            i += 1
        elif line.startswith("/*"):
            start = i
            while i < len(lines) and "*/" not in lines[i]:
                i += 1
            blocks.append("\n".join(lines[start:i + 1]))
            i += 1
        elif line.startswith(("//", ";")):
            mark = "//" if line.startswith("//") else ";"
            start = i
            while i < len(lines) and lines[i].strip().startswith(mark):
                i += 1
            blocks.append("\n".join(lines[start:i]))
        else:
            break
    return blocks


SOURCE_EXTENSIONS = {".c", ".cc", ".cpp", ".cxx", ".asm", ".nasm", ".s", ".S"}
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying)([.-].*)?$", re.IGNORECASE)
NASM_INCLUDE = re.compile(r'^\s*%include\s+["<]([^">]+)[">]', re.IGNORECASE | re.MULTILINE)
INCLUDE_DIR = re.compile(r'(?:^|\s)-I\s*("[^"]+"|\S+)')


def asm_includes(path, include_dirs, seen):
    """Adds to seen the files an assembly source pulls in with %include, recursively."""
    with open(path, errors="replace") as f:
        text = f.read()
    for name in NASM_INCLUDE.findall(text):
        for d in [os.path.dirname(path)] + include_dirs:
            candidate = os.path.abspath(os.path.join(d, name))
            if os.path.isfile(candidate):
                if candidate not in seen:
                    seen.add(candidate)
                    asm_includes(candidate, include_dirs, seen)
                break


def ninja_files(ninja, build):
    """Every source a Ninja build compiled, and every file they include.

    The sources come from the compile database, the headers from Ninja's
    dependency log, and assembly includes from the sources themselves.
    """
    files = set()
    for entry in json.loads(run_text([ninja, "-C", build, "-t", "compdb"])):
        path = os.path.abspath(os.path.join(entry["directory"], entry["file"]))
        if os.path.splitext(path)[1] not in SOURCE_EXTENSIONS or not os.path.isfile(path):
            continue
        files.add(path)
        if path.lower().endswith((".asm", ".nasm")):
            command = entry.get("command") or " ".join(entry.get("arguments", []))
            dirs = [os.path.abspath(os.path.join(entry["directory"], d.strip('"')))
                    for d in INCLUDE_DIR.findall(command)]
            asm_includes(path, dirs, files)
    for line in run_text([ninja, "-C", build, "-t", "deps"]).splitlines():
        if line.startswith("    ") and line.strip():
            files.add(os.path.abspath(os.path.join(build, line.strip())))
    return files


def ffmpeg_files(tree):
    """Every source ffmpeg's build compiled, and every file they include.

    They come from the objects and their dependency files.
    """
    src = os.path.join(tree, "src")
    files = set()
    for root, dirs, names in os.walk(tree):
        dirs[:] = [d for d in dirs if os.path.join(root, d) != src]
        for name in names:
            if name.endswith(".d"):
                with open(os.path.join(root, name), errors="replace") as f:
                    for line in f:
                        _target, sep, rest = line.partition(": ")
                        for dep in (rest if sep else line).split():
                            if dep != "\\":
                                files.add(os.path.abspath(os.path.join(tree, dep)))
            elif name.endswith(".o"):
                rel = os.path.relpath(os.path.join(root, name[:-2]), tree)
                for ext in (".c", ".cpp", ".asm", ".S"):
                    if os.path.exists(os.path.join(src, rel + ext)):
                        files.add(os.path.join(src, rel + ext))
    return files


def notices(args):
    """Writes the notice of every permissively licensed file in the build.

    The files are the sources the builds compiled and the files they
    include: ffmpeg's, the prefix's headers, and those of each Ninja build.
    The licence files of folders nested in a library's tree, where libraries
    keep bundled code, are added whole.
    """
    tree = os.path.abspath(args.tree)
    # (root, label) pairs. A file takes its label from the first root it lies under
    roots = [(os.path.join(tree, "src"), "ffmpeg"),
             (os.path.abspath(os.path.join(args.prefix, "include")), "include")]
    found = ffmpeg_files(tree)
    for spec in args.builds:
        name, build, root = spec.split("=", 2)
        roots.append((os.path.abspath(root), name))
        found |= ninja_files(args.ninja, os.path.abspath(build))

    # The file's path, its name in the notices and its root, by its case-folded path
    files = {}
    for full in found:
        key = os.path.normcase(full)
        for root, label in roots:
            if key.startswith(os.path.normcase(root) + os.sep) and os.path.isfile(full):
                files[key] = (full, label + "/" + os.path.relpath(full, root).replace(os.sep, "/"), root)
                break
    if not any(label.startswith("ffmpeg/") for _full, label, _root in files.values()):
        raise SystemExit(f"no ffmpeg source found under {tree}")

    blocks, licence_files = {}, {}
    for full, label, root in files.values():
        with open(full, encoding="utf-8", errors="replace") as f:
            text = f.read()
        kept = [b for b in leading_comments(text) if any(m in b.lower() for m in PERMISSIVE_PHRASES)]
        if kept:
            blocks.setdefault("\n\n".join(kept), []).append(label)
        d = os.path.dirname(full)
        while os.path.normcase(d).startswith(os.path.normcase(root) + os.sep):
            for name in os.listdir(d):
                path = os.path.join(d, name)
                if LICENCE_FILE.match(name) and os.path.isfile(path):
                    licence_files[os.path.normcase(path)] = (
                        path, label.split("/", 1)[0] + "/" + os.path.relpath(path, root).replace(os.sep, "/"))
            d = os.path.dirname(d)

    rule = "\n" + "=" * 72 + "\n"
    with open(args.out, "w", encoding="utf-8", newline="\n") as f:
        f.write("The notices of the permissively licensed files compiled into this\n"
                "build, or included by them. Each entry names the files, then gives\n"
                "the notice as they state it. The licence files of code that the\n"
                "libraries bundle in folders of its own follow, whole.\n")
        for text, labels in sorted(blocks.items(), key=lambda kv: sorted(kv[1])[0]):
            f.write(rule + "\n".join(sorted(labels)) + "\n\n" + text + "\n")
        for path, label in sorted(licence_files.values(), key=lambda pl: pl[1]):
            with open(path, encoding="utf-8", errors="replace") as lf:
                f.write(rule + label + "\n\n" + lf.read().rstrip() + "\n")
    print(f"notices: {len(blocks)} distinct notices from {sum(len(v) for v in blocks.values())} files, "
          f"{len(licence_files)} licence files of bundled code")


# Each kind's listing file, and the column where its names start after the
# flag columns. None marks a listing without flag columns
LISTINGS = {
    "encoder": ("encoders", 8),
    "decoder": ("decoders", 8),
    "filter": ("filters", 4),
    "muxer": ("muxers", 5),
    "demuxer": ("demuxers", 5),
    "bsf": ("bsfs", None),
    "hwaccel": ("hwaccels", None),
    "protocol": ("protocols", None),
}


def listed_names(kind, text):
    """The names in one of ffmpeg's -encoders, -filters, ... listings."""
    _file, column = LISTINGS[kind]
    names, lines = set(), text.splitlines()
    if column is not None:
        # The names follow a line of dashes under the legend
        start = next((i for i, line in enumerate(lines) if line.strip() and set(line.strip()) == {"-"}), None)
        if start is None:
            raise SystemExit(f"the {kind} listing has no legend")
        for line in lines[start + 1:]:
            if line[column:].strip():
                names.update(line[column:].split()[0].split(","))
    elif kind == "protocol":
        names.update(line.strip() for line in lines if line.startswith("  "))
    else:
        names.update(line.strip() for line in lines[1:] if line.strip())
    return names


# The kind of a decoder's hardware device type, named
# <decoder>_<device type>. No listing holds it. -h decoder=<decoder> names
# the device types
HARDWARE_DECODER = "hwdecoder"


def decodes_on(helper, decoder, device_type):
    """Whether the helper's decoder decodes on a hardware device type."""
    help_text = run_text([helper, "--run-ffmpeg", "-hide_banner", "-h", f"decoder={decoder}"])
    for line in help_text.splitlines():
        label, _, device_types = line.strip().partition(":")
        if label == "Supported hardware devices":
            return device_type in device_types.split()
    return False


def check_components(args):
    """Stops when the helper lacks a name of the component list."""
    listings = {}
    missing = []
    with open(args.list) as f:
        for line in f:
            fields = line.split("#", 1)[0].split()
            if not fields:
                continue
            if len(fields) not in (2, 3):
                raise SystemExit(f"{args.list}: not <kind> <name> [<platform>,...]: {line.strip()}")
            kind, name = fields[0], fields[1]
            platforms = fields[2].split(",") if len(fields) == 3 else PLATFORMS
            if kind not in LISTINGS and kind != HARDWARE_DECODER:
                raise SystemExit(f"{args.list}: no kind {kind}")
            if any(platform not in PLATFORMS for platform in platforms):
                raise SystemExit(f"{args.list}: a platform other than {', '.join(PLATFORMS)}: {line.strip()}")
            if args.platform not in platforms:
                continue
            if kind == HARDWARE_DECODER:
                decoder, _, device_type = name.rpartition("_")
                if not decodes_on(args.helper, decoder, device_type):
                    missing.append(f"{kind} {name}")
                continue
            if kind not in listings:
                with open(os.path.join(args.listings, LISTINGS[kind][0] + ".txt"), errors="replace") as lf:
                    listings[kind] = listed_names(kind, lf.read())
            if name not in listings[kind]:
                missing.append(f"{kind} {name}")
    if missing:
        raise SystemExit("the build lacks components remuxkit uses:\n  " + "\n  ".join(missing))
    print(f"components: every name of {os.path.basename(args.list)} is there")


def add_step(steps, run):
    """A subcommand named after its function, with the docstring as its help."""
    p = steps.add_parser(run.__name__.replace("_", "-"),
                         help=run.__doc__.splitlines()[0], description=run.__doc__)
    p.set_defaults(run=run)
    return p


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    steps = parser.add_subparsers(dest="step", required=True)

    p = add_step(steps, rename_header)
    p.add_argument("out")
    p.add_argument("objects", nargs="+")

    p = add_step(steps, check_archive)
    p.add_argument("--entry", dest="entries", action="append", default=[], help="an entry point that must be defined")
    p.add_argument("--renamed", action="append", default=[], help="a member compiled with the rename header")
    p.add_argument("objects", nargs="+")

    p = add_step(steps, check_msvc_libs)
    p.add_argument("--crt", choices=sorted(FOREIGN_RUNTIME), required=True)
    p.add_argument("--dumpbin", required=True)
    p.add_argument("libs", nargs="+")

    p = add_step(steps, check_imports)
    p.add_argument("--platform", choices=PLATFORMS, required=True)
    p.add_argument("--crt", choices=sorted(FOREIGN_RUNTIME), help="windows: the bundle's C runtime")
    p.add_argument("--dumpbin", help="windows")
    p.add_argument("--readelf", help="linux")
    p.add_argument("--glibc-floor", help="linux: the oldest glibc the helper must run on, such as 2.28")
    p.add_argument("--minos", help="macos: the deployment target")
    p.add_argument("--link-txt", required=True)
    p.add_argument("program")

    p = add_step(steps, check_linux_libs)
    p.add_argument("--readelf", required=True)
    p.add_argument("libs", nargs="+")

    p = add_step(steps, check_macos_libs)
    p.add_argument("--minos", required=True)
    p.add_argument("libs", nargs="+")

    p = add_step(steps, check_paths)
    p.add_argument("--forbid", action="append", required=True, help="a path that must not appear")
    p.add_argument("--warn", action="store_true", help="report only, and match any case")
    p.add_argument("files", nargs="+")

    p = add_step(steps, link_txt)
    p.add_argument("--platform", choices=PLATFORMS, required=True)
    p.add_argument("--config-mak", required=True)
    p.add_argument("--bundle-lib", required=True)
    p.add_argument("--prefix-lib", required=True)
    p.add_argument("--system-dir", dest="system_dirs", action="append", default=[],
                   help="linux, macos: a folder of the system's libraries")
    p.add_argument("--out", required=True)
    p.add_argument("libs", nargs="+", help="the bundle's own libraries, in link order")

    p = add_step(steps, notices)
    p.add_argument("--tree", required=True, help="the ffmpeg build tree, with the source in src/")
    p.add_argument("--prefix", required=True)
    p.add_argument("--ninja", default="ninja")
    p.add_argument("--build", dest="builds", action="append", default=[],
                   help="NAME=BUILD_DIR=SOURCE_DIR of a library's Ninja build")
    p.add_argument("--out", required=True)

    p = add_step(steps, check_components)
    p.add_argument("--list", required=True)
    p.add_argument("--listings", required=True)
    p.add_argument("--helper", required=True, help="the helper, for the hardware decoders")
    p.add_argument("--platform", choices=PLATFORMS, required=True)

    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    sys.exit(main())
