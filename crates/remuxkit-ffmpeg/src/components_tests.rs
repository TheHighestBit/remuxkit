use std::collections::HashSet;
use std::env::consts::OS;
use std::process::Command;

use super::{LinkedTool, TEST_HELPER};

/// The ffmpeg components remuxkit uses. build.sh checks each bundle
/// against this list
const COMPONENTS: &str = include_str!("../../../ci/ffmpeg/components.txt");

/// The platforms components.txt names. Each is a value of
/// `std::env::consts::OS`
const PLATFORMS: [&str; 3] = ["windows", "linux", "macos"];

/// Each kind of component with the ffmpeg CLI option that lists it. The
/// number is the column where a name starts, after the flag columns.
/// `None` marks a listing without flag columns
const LISTINGS: [(&str, &str, Option<usize>); 8] = [
    ("encoder", "-encoders", Some(8)),
    ("decoder", "-decoders", Some(8)),
    ("filter", "-filters", Some(4)),
    ("muxer", "-muxers", Some(5)),
    ("demuxer", "-demuxers", Some(5)),
    ("bsf", "-bsfs", None),
    ("hwaccel", "-hwaccels", None),
    ("protocol", "-protocols", None),
];

/// The kind of a decoder's hardware device type, named
/// `<decoder>_<device type>`. No listing holds it. `-h decoder=<decoder>`
/// names the device types
const HARDWARE_DECODER: &str = "hwdecoder";

/// build.rs checks only a bundle's pins. It accepts a bundle built before
/// a name joined components.txt
#[test]
fn test_helper_lists_every_component() {
    let components = components_on(OS);
    let mut missing = Vec::new();
    for (kind, cli_option, name_column) in LISTINGS {
        let names: Vec<&str> = (components.iter())
            .filter_map(|&(component_kind, name)| (component_kind == kind).then_some(name))
            .collect();
        if names.is_empty() {
            continue;
        }

        let listing = helper_output(&[cli_option]);
        let listed = listed_names(&listing, name_column);
        let unlisted = names.into_iter().filter(|name| !listed.contains(name));
        missing.extend(unlisted.map(|name| format!("{kind} {name}")));
    }

    let hardware_decoders =
        (components.iter()).filter_map(|&(kind, name)| (kind == HARDWARE_DECODER).then_some(name));
    for name in hardware_decoders {
        let (decoder, device_type) = name
            .rsplit_once('_')
            .unwrap_or_else(|| panic!("components.txt names no device type in {name}"));
        if !decodes_on(decoder, device_type) {
            missing.push(format!("{HARDWARE_DECODER} {name}"));
        }
    }

    assert!(
        missing.is_empty(),
        "the ffmpeg bundle lacks {}. ci/ffmpeg/build.sh builds one with every component",
        missing.join(", ")
    );
}

/// The kind and name of each component the list names for `platform`. A
/// line without platforms names a component of every platform
fn components_on(platform: &str) -> Vec<(&'static str, &'static str)> {
    let mut components = Vec::new();
    for line in COMPONENTS.lines() {
        let content = line.split_once('#').map_or(line, |(content, _)| content);
        let fields: Vec<&str> = content.split_whitespace().collect();
        let (kind, name, platforms) = match fields[..] {
            [] => continue,
            [kind, name] => (kind, name, PLATFORMS.to_vec()),
            [kind, name, platforms] => (kind, name, platforms.split(',').collect()),
            _ => panic!(
                "components.txt has a line that is not `<kind> <name> [<platform>,...]`: {line}"
            ),
        };
        assert!(
            kind == HARDWARE_DECODER || LISTINGS.iter().any(|(known, ..)| *known == kind),
            "components.txt names no kind {kind}: {line}"
        );
        assert!(
            (platforms.iter()).all(|named| PLATFORMS.contains(named)),
            "components.txt names a platform other than {PLATFORMS:?}: {line}"
        );

        if platforms.contains(&platform) {
            components.push((kind, name));
        }
    }

    components
}

/// What the helper's ffmpeg prints for `cli_options`, such as `-encoders`
fn helper_output(cli_options: &[&str]) -> String {
    let output = Command::new(TEST_HELPER)
        .args([LinkedTool::Ffmpeg.selector(), "-hide_banner"])
        .args(cli_options)
        .output()
        .expect("the bundle has its helper");
    assert!(output.status.success(), "{cli_options:?}: {output:?}");

    String::from_utf8(output.stdout).expect("ffmpeg's listings are UTF-8")
}

/// Whether `decoder` decodes on the hardware device type `device_type`
fn decodes_on(decoder: &str, device_type: &str) -> bool {
    let help = helper_output(&["-h", &format!("decoder={decoder}")]);
    (help.lines())
        .find_map(|line| line.trim().strip_prefix("Supported hardware devices:"))
        .is_some_and(|device_types| device_types.split_whitespace().any(|t| t == device_type))
}

/// The names in one of ffmpeg's listings. A listing with flag columns puts
/// a line of dashes under its legend. Each line after it has its names
/// from `name_column` on, separated by commas. A device's flags can hold a
/// space, so the names start at a fixed column. A listing without flag
/// columns has one name a line, under headings that end in `:`
fn listed_names(listing: &str, name_column: Option<usize>) -> HashSet<&str> {
    match name_column {
        Some(column) => (listing.lines())
            .skip_while(|line| !is_dash_line(line))
            .skip(1)
            .filter_map(|line| line.get(column..)?.split_whitespace().next())
            .flat_map(|names| names.split(','))
            .collect(),
        None => (listing.lines())
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.ends_with(':'))
            .collect(),
    }
}

fn is_dash_line(line: &str) -> bool {
    let line = line.trim();
    !line.is_empty() && line.bytes().all(|byte| byte == b'-')
}
