use std::collections::HashSet;
use std::env;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

fn main() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("the crate lives in crates/ of the workspace");
    let target = env::var("TARGET").expect("cargo sets TARGET");
    let windows = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");

    let pins_path = repo.join("ci").join("ffmpeg").join("pins.txt");
    // Once a build script names a path, cargo reruns it only when a named
    // path changes. A pulled pin change must still reach the checks
    println!("cargo:rerun-if-changed={}", pins_path.display());
    let pins = fs::read_to_string(&pins_path)
        .unwrap_or_else(|e| fail(format!("{}: {e}", pins_path.display())));
    let pinned_id =
        pin_value(&pins, "bundle").unwrap_or_else(|| fail("ci/ffmpeg/pins.txt names no bundle id"));
    // The source check below refuses a bundle built from other pins. So the
    // pinned ffmpeg version is the linked one
    let ffmpeg_version =
        pin_value(&pins, "ffmpeg").unwrap_or_else(|| fail("ci/ffmpeg/pins.txt pins no ffmpeg"));
    println!("cargo:rustc-env=REMUXKIT_FFMPEG_VERSION={ffmpeg_version}");
    write_library_versions(&pins, &watched_text(&repo.join("Cargo.lock")));

    let bundles_path = repo.join("ci").join("ffmpeg").join("bundles.txt");
    println!("cargo:rerun-if-changed={}", bundles_path.display());
    let bundles = fs::read_to_string(&bundles_path).unwrap_or_default();
    let how_to_get_bundle = how_to_make_bundle(&target, lists_bundle(&bundles, pinned_id, &target));

    println!("cargo:rerun-if-env-changed=REMUXKIT_FFMPEG_DIR");
    // rustc and the linker read paths from another folder than this script.
    // A relative REMUXKIT_FFMPEG_DIR is taken from the workspace root, and
    // every path given to them is absolute
    let bundle = match env::var_os("REMUXKIT_FFMPEG_DIR") {
        Some(dir) if !dir.is_empty() => repo.join(dir),
        _ => repo.join("ffmpeg-bundle").join(&target),
    };
    let helper = if windows {
        "remuxkit-ffmpeg-tool.exe"
    } else {
        "remuxkit-ffmpeg-tool"
    };
    println!(
        "cargo:rustc-env=REMUXKIT_FFMPEG_TEST_HELPER={}",
        bundle.join("bin").join(helper).display()
    );

    write_notices(repo, &target, &bundle);

    let manifest_path = bundle.join("manifest.txt");
    let link_path = bundle.join("link.txt");
    // `cargo check`, clippy and rust-analyzer never link, so they work
    // without a bundle
    let Ok(manifest) = fs::read_to_string(&manifest_path) else {
        // A named path that does not exist makes cargo rerun this script on
        // every build, and rebuild every crate that depends on this one. A
        // new bundle changes its parent folder, which exists
        if let Some(parent) = bundle.parent().filter(|parent| parent.is_dir()) {
            println!("cargo:rerun-if-changed={}", parent.display());
        }
        println!(
            "cargo:warning=No ffmpeg bundle at {}, so linking will fail. {}",
            bundle.display(),
            how_to_get_bundle
        );
        return;
    };
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    println!("cargo:rerun-if-changed={}", link_path.display());

    let bundle_id = manifest_value(&manifest, "bundle").unwrap_or("without an id");
    if bundle_id != pinned_id {
        fail(format!(
            "The ffmpeg bundle at {} is {bundle_id}, but ci/ffmpeg/pins.txt pins {pinned_id}. {}",
            bundle.display(),
            how_to_get_bundle
        ));
    }

    let bundle_target = manifest_value(&manifest, "target").unwrap_or("no target");
    if bundle_target != target {
        fail(format!(
            "The ffmpeg bundle at {} is built for {bundle_target}, not for {target}",
            bundle.display()
        ));
    }

    // A pin changed without a new bundle id still stops the build
    let pin_lines: HashSet<Vec<&str>> = pins
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    let sources = manifest
        .lines()
        .filter_map(|line| line.strip_prefix("source="));
    for source in sources {
        if !pin_lines.contains(&source.split_whitespace().collect::<Vec<_>>()) {
            fail(format!(
                "The ffmpeg bundle at {} is built from `{}`, which ci/ffmpeg/pins.txt no \
                 longer pins. {}",
                bundle.display(),
                source.trim(),
                how_to_get_bundle
            ));
        }
    }

    if windows {
        check_c_runtime(manifest_value(&manifest, "crt"));
    }

    // The shim links before the libraries it calls. GNU ld takes a
    // library's symbols only for the objects before it
    compile_decoding_shim(&bundle);

    let link_txt = fs::read_to_string(&link_path)
        .unwrap_or_else(|e| fail(format!("{}: {e}", link_path.display())));
    emit_link_lines(&bundle, &link_txt);
}

/// Compiles shim/decode.c against the bundle's headers, into a static
/// library in OUT_DIR. shim/vulkan.c joins it on Windows and Linux, whose
/// bundles carry the Vulkan headers. The library stays out of this crate's
/// rlib, as the bundle's libraries do
fn compile_decoding_shim(bundle: &Path) {
    let mut files = vec![Path::new("shim").join("decode.c")];
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        files.push(Path::new("shim").join("vulkan.c"));
    }
    for file in &files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    // Without the bundle's headers, a C compiler on Linux finds the
    // system's ffmpeg headers. Their structs need not match the bundle's
    let include = bundle.join("include");
    if !include.join("libavutil").join("avconfig.h").is_file() {
        fail(format!(
            "The ffmpeg bundle at {} has no headers in include/",
            bundle.display()
        ));
    }

    cc::Build::new()
        .files(&files)
        .include(&include)
        .cargo_metadata(false)
        .compile("remuxkit_decode");

    let out_dir = env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    println!("cargo:rustc-link-search=native={out_dir}");
    println!("cargo:rustc-link-lib=static:-bundle=remuxkit_decode");
}

/// The field after `name` on its pins.txt line
fn pin_value<'a>(pins: &'a str, name: &str) -> Option<&'a str> {
    pins.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(name) {
            fields.next()
        } else {
            None
        }
    })
}

/// Writes library_versions.rs to OUT_DIR. lib.rs includes the file as
/// `LIBRARY_VERSIONS`. Every platform's bundle holds the three libraries
/// named beside ffmpeg. The source check in `main` refuses a bundle built
/// from other pins. So a pinned version is the linked one
fn write_library_versions(pins: &str, lock: &str) {
    let pinned = |name: &str| {
        pin_value(pins, name).unwrap_or_else(|| fail(format!("ci/ffmpeg/pins.txt pins no {name}")))
    };
    // The pin's version carries the fork's name, as `4.3.1-hdr`
    let svt_av1_hdr = pinned("svt-av1").strip_suffix("-hdr").unwrap_or_else(|| {
        fail("The svt-av1 that ci/ffmpeg/pins.txt pins is not SVT-AV1-HDR, which build.rs names")
    });
    let locked = |name: &str| {
        locked_version(lock, name)
            .unwrap_or_else(|| fail(format!("Cargo.lock does not hold one version of {name}")))
    };
    let versions = [
        ("ffmpeg", pinned("ffmpeg")),
        ("x265", pinned("x265")),
        ("SVT-AV1-HDR", svt_av1_hdr),
        ("libopus", pinned("opus")),
        ("dolby_vision", locked("dolby_vision")),
        ("hdr10plus", locked("hdr10plus")),
    ];

    let rows: String = (versions.iter())
        .map(|(name, version)| format!("    ({name:?}, {version:?}),\n"))
        .collect();
    let out_dir = env::var_os("OUT_DIR").expect("cargo sets OUT_DIR");
    let path = Path::new(&out_dir).join("library_versions.rs");
    fs::write(&path, format!("&[\n{rows}]\n"))
        .unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
}

/// The version of the package `name` in Cargo.lock. `None` when the lock
/// holds no such package, or holds it in more than one version
fn locked_version<'a>(lock: &'a str, name: &str) -> Option<&'a str> {
    let name_line = format!("name = \"{name}\"");
    let mut lines = lock.lines();
    let mut versions = Vec::new();
    while let Some(line) = lines.next() {
        if line == name_line {
            let version = lines.next()?.strip_prefix("version = \"")?;
            versions.push(version.strip_suffix('"')?);
        }
    }

    match versions[..] {
        [version] => Some(version),
        _ => None,
    }
}

/// The value of the manifest's `key=value` line
fn manifest_value<'a>(manifest: &'a str, key: &str) -> Option<&'a str> {
    manifest
        .lines()
        .find_map(|line| line.trim_end().strip_prefix(key)?.strip_prefix('='))
}

/// Whether bundles.txt lists a prebuilt bundle `bundle_id` for `target`
fn lists_bundle(bundles: &str, bundle_id: &str, target: &str) -> bool {
    bundles.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some(bundle_id) && fields.next() == Some(target)
    })
}

/// How to get a bundle. fetch.sh is named only when bundles.txt lists the
/// bundle
fn how_to_make_bundle(target: &str, fetchable: bool) -> String {
    let command = match target {
        "x86_64-pc-windows-msvc" => r"ci\ffmpeg\msvc-env.bat",
        "x86_64-unknown-linux-gnu" => "ci/ffmpeg/linux-docker.sh",
        "aarch64-apple-darwin" => "ci/ffmpeg/build.sh",
        _ => {
            return "Bundles exist for x86_64-pc-windows-msvc, x86_64-unknown-linux-gnu \
                    and aarch64-apple-darwin."
                .to_owned();
        }
    };

    if fetchable {
        // On Windows, `bash` can be WSL's, which runs fetch.sh as Linux
        let shell = if target.contains("windows") {
            " from Git Bash"
        } else {
            ""
        };
        format!(
            "Fetch one with `bash ci/ffmpeg/fetch.sh --target {target}`{shell}, build one with \
             {command}, or set REMUXKIT_FFMPEG_DIR to a bundle's folder."
        )
    } else {
        format!("Build one with {command}, or set REMUXKIT_FFMPEG_DIR to a bundle's folder.")
    }
}

/// Two C runtimes in one process can lose ffprobe's output. link.exe only
/// warns about the mix (LNK4098)
fn check_c_runtime(bundle_crt: Option<&str>) {
    let features = env::var("CARGO_CFG_TARGET_FEATURE").unwrap_or_default();
    let static_crt = features.split(',').any(|feature| feature == "crt-static");
    match (bundle_crt, static_crt) {
        (Some("mt"), true) | (Some("md"), false) => {}
        (Some("mt"), false) => fail(
            "The ffmpeg bundle uses the static C runtime (/MT), but this build links Rust \
             against the DLL runtime. .cargo/config.toml asks for the static one, but cargo \
             reads that file only inside the repository, and RUSTFLAGS or \
             CARGO_ENCODED_RUSTFLAGS replace its flags. Add `-C target-feature=+crt-static` \
             to RUSTFLAGS, or set CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS instead, \
             which adds to the config's flags.",
        ),
        (Some("md"), true) => fail(
            "The ffmpeg bundle uses the DLL C runtime (/MD), but this build links Rust \
             against the static one. Take `+crt-static` out of .cargo/config.toml and \
             RUSTFLAGS.",
        ),
        (Some(crt), _) => fail(format!(
            "The ffmpeg bundle's manifest names a C runtime build.rs does not know: {crt}"
        )),
        (None, _) => fail("The ffmpeg bundle's manifest names no C runtime"),
    }
}

fn emit_link_lines(bundle: &Path, link_txt: &str) {
    let lines = link_txt
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    for line in lines {
        match line.split_once('=') {
            Some(("search", dir)) => {
                println!(
                    "cargo:rustc-link-search=native={}",
                    bundle.join(dir).display()
                );
            }
            // `-bundle` keeps the static libraries out of this crate's rlib.
            // The binaries' link then reads them from the bundle, in
            // link.txt's order
            Some(("static", name)) => println!("cargo:rustc-link-lib=static:-bundle={name}"),
            Some(("dylib", name)) => println!("cargo:rustc-link-lib=dylib={name}"),
            Some(("framework", name)) => println!("cargo:rustc-link-lib=framework={name}"),
            _ => fail(format!(
                "The bundle's link.txt has a line build.rs does not know: {line}"
            )),
        }
    }
}

/// Writes the binaries' notices to notices.txt in OUT_DIR, each part under a
/// banner. lib.rs includes the file as `NOTICES`. A part that is missing is
/// replaced by a line that says so. notice_parts.rs beside it holds each
/// part's title and the byte range of its text, since a quoted licence can
/// hold a line that looks like a banner
fn write_notices(repo: &Path, target: &str, bundle: &Path) {
    let notices_dir = repo.join("ci").join("notices");
    let gpl = watched_text(&repo.join("COPYING"));
    let parts = [
        ("The GNU General Public License, version 3", gpl.clone()),
        (
            "ffmpeg and the libraries it links",
            bundle_notices(bundle, &gpl),
        ),
        (
            "Rust crates",
            crate_notices(repo, &notices_dir.join("crates"), target),
        ),
        ("Fonts", font_notices(repo, &notices_dir)),
    ];

    let rule = "=".repeat(80);
    let mut notices = String::new();
    let mut ranges = String::new();
    for (title, text) in parts {
        notices.push_str(&format!("{rule}\n{title}\n{rule}\n\n"));
        let start = notices.len();
        notices.push_str(text.trim_matches('\n'));
        ranges.push_str(&format!("    ({title:?}, {start}, {}),\n", notices.len()));
        notices.push_str("\n\n");
    }

    let out_dir = env::var_os("OUT_DIR").expect("cargo sets OUT_DIR");
    for (name, contents) in [
        ("notices.txt", notices.trim_end().to_owned() + "\n"),
        ("notice_parts.rs", format!("&[\n{ranges}]\n")),
    ] {
        let path = Path::new(&out_dir).join(name);
        fs::write(&path, contents).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
    }
}

/// Reads a file and makes cargo rerun this script when the file changes
fn watched_text(path: &Path) -> String {
    println!("cargo:rerun-if-changed={}", path.display());
    read_text(path)
}

/// A file's text. Bytes that are not UTF-8 become U+FFFD, and line ends
/// become `\n`
fn read_text(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));

    String::from_utf8_lossy(&bytes).replace("\r\n", "\n")
}

fn push_file(notices: &mut String, name: &str, text: &str) {
    notices.push_str(&format!("\n--- {name} ---\n\n{}\n", text.trim_end()));
}

/// The texts of the files in the bundle's `licences/` folder, each under its
/// path. A copy of the GPL text is named, not repeated.
/// The files are not watched one by one: they come with the bundle's
/// manifest, which cargo watches
fn bundle_notices(bundle: &Path, gpl: &str) -> String {
    let licences = bundle.join("licences");
    let mut files = Vec::new();
    collect_files(&licences, &mut files);
    if files.is_empty() {
        return format!(
            "No ffmpeg bundle at {}, so its notices are missing.\n",
            bundle.display()
        );
    }

    files.sort();
    let mut notices = String::new();
    for file in files {
        let name = file.strip_prefix(&licences).unwrap_or(&file);
        let name = name.to_string_lossy().replace('\\', "/");
        let text = read_text(&file);
        if text.trim() == gpl.trim() {
            push_file(
                &mut notices,
                &name,
                "The GNU General Public License, version 3, above.",
            );
        } else {
            push_file(&mut notices, &name, &text);
        }
    }

    notices
}

fn collect_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            collect_files(&path, files);
        } else {
            files.push(path);
        }
    }
}

/// The crates' notices that ci/notices/crates.sh writes for `target`
fn crate_notices(repo: &Path, crates_dir: &Path, target: &str) -> String {
    let release = env::var("PROFILE").as_deref() == Ok("release");
    let path = crates_dir.join(format!("{target}.txt"));
    if !path.is_file() {
        // A named path that does not exist makes cargo rerun this script on
        // every build. A new file changes its folder, which exists
        println!("cargo:rerun-if-changed={}", crates_dir.display());
        if release {
            println!(
                "cargo:warning=The notices lack the Rust crates' licences. Run \
                 ci/notices/crates.sh, then build again."
            );
        }
        return "This build has no notices for the Rust crates. ci/notices/crates.sh writes \
                them.\n"
            .to_owned();
    }

    // A dependency added or updated after crates.sh ran is missing from the
    // file
    let lock = repo.join("Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let modified = |path: &Path| {
        fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    };
    if release && modified(&lock) > modified(&path) {
        println!(
            "cargo:warning=Cargo.lock changed after ci/notices/crates.sh wrote the Rust crates' \
             notices. Run it again, then build again."
        );
    }

    watched_text(&path)
}

/// fonts.txt, then the licences of the fonts the GUI embeds
fn font_notices(repo: &Path, notices_dir: &Path) -> String {
    let mut notices = watched_text(&notices_dir.join("fonts.txt"));
    for name in [
        "crates/remuxkit/fonts/OFL.txt",
        "crates/remuxkit/fonts/ISC.txt",
    ] {
        push_file(&mut notices, name, &watched_text(&repo.join(name)));
    }

    notices
}

fn fail(message: impl Display) -> ! {
    eprintln!("{message}");
    process::exit(1)
}
