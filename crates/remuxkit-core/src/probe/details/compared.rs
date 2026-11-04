use super::{ComparedRow, Section, SectionBody};
use crate::probe::colour_names::{matrix_name, matroska_range_name, primaries_name, transfer_name};
use crate::probe::{CodedHeaders, ColorInfo, Hdr10Info, MasteringPrimaries, TrackHeader};

/// Where the colour and the static HDR values of a video track come from,
/// in the order the compared sections show them. ffprobe's stream is what
/// its demuxer and its decoder declare of the stream. The coded values are
/// what the stream's own headers say. ffmpeg fills the first frame's gaps
/// from the container
pub(super) const SOURCES: &[&str] = &["track entry", "ffprobe stream", "coded", "first frame"];

/// The rows of COLOUR, in their order
const COLOUR_ROWS: [&str; 5] = ["primaries", "transfer", "matrix", "range", "chroma siting"];

/// The rows of STATIC HDR10, in their order
const STATIC_ROWS: [&str; 8] = [
    "MaxCLL (nits)",
    "MaxFALL (nits)",
    "mastering floor (nits)",
    "mastering peak (nits)",
    "red",
    "green",
    "blue",
    "white point",
];

/// A source's value for a compared row: the text it shows, and the key it
/// is compared by. A value without a key is compared with none
type Sourced = Option<(String, Option<String>)>;

/// The colour of each source, side by side. The entry and the headers
/// code their values, and the codes show beside ffmpeg's names. `stream`
/// and `frame` are ffprobe's, with their sitings. `coded` is `None` when
/// the probe did not read the stream's headers
pub(super) fn colour_section(
    header: &TrackHeader,
    (stream, stream_siting): (&ColorInfo, Option<&str>),
    coded: Option<&CodedHeaders>,
    (frame, frame_siting): (&ColorInfo, Option<&str>),
) -> Section {
    let TrackHeader {
        color_primaries,
        color_transfer_characteristics,
        color_matrix_coefficients,
        color_range,
        chroma_siting,
        ..
    } = header;
    let entry = [
        with_name(*color_primaries, primaries_name),
        with_name(*color_transfer_characteristics, transfer_name),
        with_name(*color_matrix_coefficients, matrix_name),
        with_name(*color_range, matroska_range_name),
        siting_of_entry(*chroma_siting),
    ];
    let sources = [
        Some(entry),
        Some(declared_colour(stream, stream_siting)),
        coded.map(coded_colour),
        Some(declared_colour(frame, frame_siting)),
    ];

    Section {
        title: "COLOUR",
        body: SectionBody::Compared {
            sources: SOURCES,
            rows: rows(&COLOUR_ROWS, &sources),
        },
    }
}

/// The static HDR10 values of each source, side by side. `coded` is the
/// values of the stream's headers, `None` when they hold none or were not
/// read
pub(super) fn static_hdr10_rows(
    header: &TrackHeader,
    stream: Option<&Hdr10Info>,
    coded: Option<&Hdr10Info>,
    frame: Option<&Hdr10Info>,
) -> Vec<ComparedRow> {
    let sources = [
        Some(entry_static_values(header)),
        stream.map(static_values),
        coded.map(static_values),
        frame.map(static_values),
    ];

    rows(&STATIC_ROWS, &sources)
}

/// A compared row for each of `names`. `sources` holds each source's value
/// for each row, or `None` for a source that gives no values
fn rows<const N: usize>(
    names: &[&'static str; N],
    sources: &[Option<[Sourced; N]>; 4],
) -> Vec<ComparedRow> {
    let row = |(at, name): (usize, &&'static str)| {
        let values = sources
            .each_ref()
            .map(|values| values.as_ref().and_then(|v| v[at].clone()));
        compared(name, values)
    };

    names.iter().enumerate().map(row).collect()
}

/// A compared row of `values`, which disagree when two of their keys
/// differ
fn compared<const N: usize>(name: &'static str, values: [Sourced; N]) -> ComparedRow {
    let mut keys = (values.iter().flatten()).filter_map(|(_, key)| key.as_ref());
    let differs = match keys.next() {
        Some(first) => keys.any(|key| key != first),
        None => false,
    };

    ComparedRow {
        name,
        values: values
            .into_iter()
            .map(|value| value.map(|(text, _)| text))
            .collect(),
        differs,
    }
}

/// The colour ffprobe names in `colour`, then `siting`, in the order of
/// COLOUR's rows
fn declared_colour(colour: &ColorInfo, siting: Option<&str>) -> [Sourced; 5] {
    let ColorInfo {
        primaries,
        transfer,
        matrix,
        range,
    } = colour;
    let name = |name: &Option<String>| named(name.as_deref());

    [
        name(primaries),
        name(transfer),
        name(matrix),
        name(range),
        named(siting),
    ]
}

/// The colour the stream's headers code, in the order of COLOUR's rows.
/// The range is a flag, which shows by its name alone
fn coded_colour(coded: &CodedHeaders) -> [Sourced; 5] {
    let CodedHeaders {
        primaries,
        transfer,
        matrix,
        full_range,
        chroma_location,
        // STATIC HDR10 shows them
        hdr10: _,
    } = coded;
    let code = |code: &Option<u8>| code.map(u64::from);
    let range = full_range.map(|full| if full { "pc" } else { "tv" });

    [
        with_name(code(primaries), primaries_name),
        with_name(code(transfer), transfer_name),
        with_name(code(matrix), matrix_name),
        named(range),
        named(*chroma_location),
    ]
}

/// The value of a name ffmpeg gives. `None` without one
fn named(name: Option<&str>) -> Sourced {
    let name = name?;

    Some((name.to_owned(), known_name(name)))
}

/// `name` as a key to compare by. A name that says it is unspecified has
/// none
fn known_name(name: &str) -> Option<String> {
    (!matches!(name, "unknown" | "unspecified" | "reserved")).then(|| name.to_owned())
}

/// The value of a colour `code`, with the name `name_of` gives it. A code
/// without a name shows alone, and is compared with none
fn with_name(code: Option<u64>, name_of: fn(u64) -> Option<&'static str>) -> Sourced {
    let code = code?;

    Some(match name_of(code) {
        Some(name) => (format!("{name} ({code})"), known_name(name)),
        None => (code.to_string(), None),
    })
}

/// The siting an entry's horizontal and vertical codes give, by ffprobe's
/// name for it
fn siting_of_entry(siting: Option<(u64, u64)>) -> Sourced {
    let (horizontal, vertical) = siting?;
    // 1 is co-sited with the first luma sample, 2 is halfway to the next
    let name = match (horizontal, vertical) {
        (1, 1) => Some("topleft"),
        (2, 1) => Some("top"),
        (1, 2) => Some("left"),
        (2, 2) => Some("center"),
        _ => None,
    };

    Some(match name {
        Some(name) => (
            format!("{name} ({horizontal},{vertical})"),
            Some(name.to_owned()),
        ),
        None => (format!("{horizontal},{vertical}"), None),
    })
}

/// The values of `info` in the order of STATIC HDR10's rows
fn static_values(info: &Hdr10Info) -> [Sourced; 8] {
    let Hdr10Info {
        max_cll,
        max_fall,
        min_luminance,
        max_luminance,
        mastering_primaries,
    } = info;
    let [red, green, blue, white_point] = match mastering_primaries {
        Some(MasteringPrimaries {
            red,
            green,
            blue,
            white_point,
        }) => [red, green, blue, white_point].map(|point| Some(point_pair(*point))),
        None => [None, None, None, None],
    };

    [
        max_cll.map(light_pair),
        max_fall.map(light_pair),
        min_luminance.map(decimal_pair),
        max_luminance.map(decimal_pair),
        red,
        green,
        blue,
        white_point,
    ]
}

/// The values of a track entry in the order of STATIC HDR10's rows
fn entry_static_values(header: &TrackHeader) -> [Sourced; 8] {
    let TrackHeader {
        max_content_light,
        max_frame_light,
        min_luminance,
        max_luminance,
        chromaticity_coordinates,
        white_color_coordinates,
        ..
    } = header;
    let primary = |at: usize| chromaticity_coordinates.map(|points| point_pair(points[at]));

    [
        max_content_light.map(light_pair),
        max_frame_light.map(light_pair),
        min_luminance.map(decimal_pair),
        max_luminance.map(decimal_pair),
        primary(0),
        primary(1),
        primary(2),
        white_color_coordinates.map(point_pair),
    ]
}

/// A light level shown as it is. 0 is the value for unknown, so it is
/// compared with none
fn light_pair(value: impl Into<u64>) -> (String, Option<String>) {
    let value = value.into();

    (value.to_string(), (value > 0).then(|| value.to_string()))
}

/// `value` shown and keyed to four decimals
fn decimal_pair(value: f64) -> (String, Option<String>) {
    let text = decimal_text(value);
    (text.clone(), Some(text))
}

/// The point `(x, y)` shown and keyed to four decimals
pub(super) fn point_pair((x, y): (f64, f64)) -> (String, Option<String>) {
    let text = format!("{}, {}", decimal_text(x), decimal_text(y));
    (text.clone(), Some(text))
}

/// `value` to four decimals, without the zeros at its end
pub(super) fn decimal_text(value: f64) -> String {
    let text = format!("{value:.4}");
    let text = text.trim_end_matches('0').trim_end_matches('.');

    match text {
        "-0" => "0".to_owned(),
        text => text.to_owned(),
    }
}
