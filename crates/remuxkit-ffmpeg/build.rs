use std::collections::HashSet;
use std::env;
use std::fmt::Display;
use std::fs;
use std::path::Path;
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

    let link_txt = fs::read_to_string(&link_path)
        .unwrap_or_else(|e| fail(format!("{}: {e}", link_path.display())));
    emit_link_lines(&bundle, &link_txt);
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

fn fail(message: impl Display) -> ! {
    eprintln!("{message}");
    process::exit(1)
}
