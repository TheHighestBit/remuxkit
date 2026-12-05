use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use muxkit::ebml::{vint_length, write_vint};
use muxkit::id;

use super::{ExtractError, SourceExtraction, TrackExtraction, TrackFile, extract};
use crate::testing::{Element, block, matroska};

/// The VPS of a 64 by 64 Main stream
pub(super) const HEVC_VPS: &[u8] = &[
    0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x1E, 0x92, 0x80, 0x90,
];

/// The SPS of the stream of `HEVC_VPS`
pub(super) const HEVC_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x1E, 0xA0, 0x20, 0x81, 0x05, 0x96, 0x4A, 0x92, 0x4C, 0xAF, 0x01, 0x68, 0x08, 0x00, 0x00,
    0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xC0, 0x40,
];

/// The PPS of the stream of `HEVC_VPS`
pub(super) const HEVC_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x22, 0x40];

/// The start of an IDR_N_LP slice of an I picture of the stream
pub(super) const HEVC_IDR: &[u8] = &[
    0x28, 0x01, 0xAF, 0x1D, 0x80, 0xBA, 0xD7, 0xC2, 0xAC, 0x63, 0x9D, 0xB8,
];

/// The start of a TRAIL_R slice of a P picture of the stream
pub(super) const HEVC_TRAIL: &[u8] = &[
    0x02, 0x01, 0xD0, 0x09, 0x7E, 0x11, 0x18, 0xEC, 0xB7, 0x1F, 0x93, 0xE3,
];

/// The units of the Annex B stream `stream`, each with the start code
/// ahead of it. A zero byte ahead of a code of three bytes belongs to the
/// code
pub(super) fn annex_b_units(stream: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut codes = Vec::new();
    let mut at = 0;
    while let Some(found) = stream[at..].windows(3).position(|bytes| bytes == [0, 0, 1]) {
        let found = at + found;
        let start = match found > 0 && stream[found - 1] == 0 {
            true => found - 1,
            false => found,
        };
        codes.push((start, found + 3));
        at = found + 3;
    }

    let ends = (codes.iter().skip(1).map(|&(start, _)| start)).chain([stream.len()]);
    (codes.iter().zip(ends))
        .map(|(&(start, unit), end)| (&stream[start..unit], &stream[unit..end]))
        .collect()
}

/// The HEVC stream `stream` with a zero byte added ahead of the start code
/// of each unit that opens an access unit, where its code has three bytes
/// (H.265 B.2.2). A unit opens one where it is the first after a picture's
/// slices of an AUD, a parameter set, a prefix SEI, a unit of types 41 to
/// 44 or 48 to 55, or a slice that opens its picture (H.265 7.4.2.4.4).
/// The stream's first unit opens one
pub(super) fn with_a_zero_byte_ahead_of_each_access_unit(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(stream.len());
    let mut after_a_slice = true;
    for (code, unit) in annex_b_units(stream) {
        let kind = (unit[0] >> 1) & 0x3F;
        let slice = kind < 32;
        let opens = match slice {
            true => unit.get(2).is_some_and(|byte| byte & 0x80 != 0),
            false => matches!(kind, 32..=35 | 39 | 41..=44 | 48..=55),
        };
        if after_a_slice && opens {
            after_a_slice = false;
            if code.len() == 3 {
                out.push(0);
            }
        }

        after_a_slice |= slice;
        out.extend_from_slice(code);
        out.extend_from_slice(unit);
    }

    out
}

/// An Ogg page without its serial number, sequence number and checksum
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OggPage {
    pub(super) flags: u8,
    pub(super) granule: u64,
    pub(super) lacing: Vec<u8>,
    pub(super) packets: Vec<u8>,
}

/// The pages of the Ogg stream `bytes`
pub(super) fn ogg_pages(mut bytes: &[u8]) -> Vec<OggPage> {
    let mut pages = Vec::new();
    while !bytes.is_empty() {
        assert_eq!(&bytes[..4], b"OggS");
        let segments = usize::from(bytes[26]);
        let lacing = bytes[27..27 + segments].to_vec();
        let body = lacing.iter().map(|&size| usize::from(size)).sum::<usize>();
        let at = 27 + segments;
        pages.push(OggPage {
            flags: bytes[5],
            granule: u64::from_le_bytes(bytes[6..14].try_into().unwrap()),
            lacing,
            packets: bytes[at..at + body].to_vec(),
        });
        bytes = &bytes[at + body..];
    }

    pages
}

/// One Matroska file made in process, and the tracks extracted from it
pub(super) struct Case {
    pub(super) name: &'static str,
    pub(super) entries: Vec<Element>,
    pub(super) clusters: Vec<Element>,
    /// Each track's number and its golden's file name. Tracks are numbered
    /// from 1 in the order of their entries, so mkvextract's id is the
    /// number less 1
    pub(super) outputs: Vec<(u64, &'static str)>,
}

pub(super) fn goldens() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src/extract/goldens")
}

/// `count` bytes, `seed` telling frames apart. Two zeros never follow
/// each other
pub(super) fn frame(seed: u8, count: usize) -> Vec<u8> {
    (0..count)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

pub(super) fn audio(rate: f64, channels: u64, bit_depth: Option<u64>) -> Element {
    let mut fields = vec![
        Element::Data(id::SAMPLING_FREQUENCY, rate.to_be_bytes().to_vec()),
        Element::uint(id::CHANNELS, channels),
    ];
    fields.extend(bit_depth.map(|bits| Element::uint(id::BIT_DEPTH, bits)));
    Element::Master(id::AUDIO, fields)
}

pub(super) fn video(width: u64, height: u64) -> Element {
    Element::Master(
        id::VIDEO,
        vec![
            Element::uint(id::PIXEL_WIDTH, width),
            Element::uint(id::PIXEL_HEIGHT, height),
        ],
    )
}

/// A TrackEntry of track `number`, of `kind` 1 for video or 2 for audio
pub(super) fn entry(number: u64, kind: u64, codec_id: &str, rest: Vec<Element>) -> Element {
    let mut fields = vec![
        Element::uint(id::TRACK_NUMBER, number),
        Element::uint(id::TRACK_UID, 100 + number),
        Element::uint(id::TRACK_TYPE, kind),
        Element::Data(id::CODEC_ID, codec_id.as_bytes().to_vec()),
    ];
    fields.extend(rest);
    Element::Master(id::TRACK_ENTRY, fields)
}

/// ContentEncodings of one compression of `algorithm` over `scope`
pub(super) fn compressed(scope: u64, algorithm: u64, settings: &[u8]) -> Element {
    let mut compression = vec![Element::uint(id::CONTENT_COMP_ALGO, algorithm)];
    if !settings.is_empty() {
        compression.push(Element::Data(id::CONTENT_COMP_SETTINGS, settings.to_vec()));
    }
    let encoding = vec![
        Element::uint(id::CONTENT_ENCODING_SCOPE, scope),
        Element::Master(id::CONTENT_COMPRESSION, compression),
    ];
    Element::Master(
        id::CONTENT_ENCODINGS,
        vec![Element::Master(id::CONTENT_ENCODING, encoding)],
    )
}

/// The Matroska file of `case`, its ticks a millisecond
pub(super) fn file(case: &Case) -> Vec<u8> {
    let info = Element::Master(
        id::INFO,
        vec![
            Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
            Element::Data(id::MUXING_APP, b"test".to_vec()),
            Element::Data(id::WRITING_APP, b"test".to_vec()),
        ],
    );
    let mut segment = vec![info, Element::Master(id::TRACKS, case.entries.clone())];
    segment.extend(case.clusters.iter().cloned());
    matroska(segment)
}

/// A SimpleBlock keyframe of `track` holding `frames`, laced as `lacing`
pub(super) fn laced(track: u64, timecode: i16, lacing: u8, frames: &[Vec<u8>]) -> Element {
    let mut data = vec![(frames.len() - 1) as u8];
    let last = frames.len() - 1;
    match lacing {
        0x02 => {
            for frame in &frames[..last] {
                data.extend(std::iter::repeat_n(255, frame.len() / 255));
                data.push((frame.len() % 255) as u8);
            }
        }
        0x06 => {
            let first = frames[0].len() as u64;
            write_vint(&mut data, first, vint_length(first));
            for pair in frames[..last].windows(2) {
                // a one-byte signed difference, biased by 63
                let difference = pair[1].len() as i64 - pair[0].len() as i64;
                write_vint(&mut data, (difference + 63) as u64, 1);
            }
        }
        _ => {}
    }
    data.extend(frames.concat());
    Element::Data(
        id::SIMPLE_BLOCK,
        block(track, timecode, 0x80 | lacing, &data),
    )
}

/// A SimpleBlock that is no keyframe
pub(super) fn delta_block(track: u64, timecode: i16, frame: &[u8]) -> Element {
    Element::Data(id::SIMPLE_BLOCK, block(track, timecode, 0, frame))
}

/// Writes `case`'s file into `dir`, and extracts each of its outputs
/// there. Returns the input's path
pub(super) fn extracted(case: &Case, dir: &Path) -> Result<PathBuf, ExtractError> {
    let input = dir.join(format!("{}.mkv", case.name));
    std::fs::write(&input, file(case)).unwrap();
    let tracks = (case.outputs.iter()).map(|&(number, name)| (number, dir.join(name)));
    let extraction = tracks_of(&input, tracks);
    extract(&extraction, &mut |_| {}, &AtomicBool::new(false))?;

    Ok(input)
}

/// The extraction from `input` of each track by its number, to its path.
/// Messages name a track by its number
pub(super) fn tracks_of(
    input: &Path,
    tracks: impl IntoIterator<Item = (u64, PathBuf)>,
) -> SourceExtraction {
    let tracks = tracks.into_iter().map(|(number, path)| TrackExtraction {
        number,
        label: number.to_string(),
        path,
        file: TrackFile::OfCodec,
    });

    SourceExtraction {
        source: input.to_owned(),
        tracks: tracks.collect(),
        ..SourceExtraction::default()
    }
}

/// The files of the golden `name`. A VobSub golden is a pair
fn golden_files(name: &str) -> Vec<String> {
    match name.strip_suffix(".idx") {
        Some(stem) => vec![format!("{stem}.idx"), format!("{stem}.sub")],
        None => vec![name.to_owned()],
    }
}

/// Asserts that each file extracted from `cases` is its golden. A golden
/// of text, recorded on Windows, ends its lines in LF on other platforms.
/// mkvextract writes no zero byte ahead of an HEVC access unit, which
/// H.265 B.2.2 asks for, and remuxkit writes
pub(super) fn assert_cases_match_goldens(cases: &[Case]) {
    let dir = tempfile::tempdir().unwrap();
    for case in cases {
        extracted(case, dir.path()).unwrap();
        for file in case.outputs.iter().flat_map(|(_, name)| golden_files(name)) {
            let mut golden = std::fs::read(goldens().join(&file)).unwrap();
            let text = [".srt", ".ass", ".ssa", ".idx"]
                .iter()
                .any(|ext| file.ends_with(ext));
            if text && !cfg!(windows) {
                golden = String::from_utf8_lossy(&golden)
                    .replace("\r\n", "\n")
                    .into_bytes();
            }
            if file.ends_with(".hevc") {
                golden = with_a_zero_byte_ahead_of_each_access_unit(&golden);
            }

            let ours = std::fs::read(dir.path().join(&file)).unwrap();
            assert!(
                ours == golden,
                "{file} differs from mkvextract's: {} bytes against {}",
                ours.len(),
                golden.len()
            );
        }
    }
}

/// Writes the goldens of `cases` with the dev `tools/` mkvextract
pub(super) fn record_goldens(cases: &[Case]) {
    let mkvextract = crate::testing::dev_tool("mkvextract").expect("tools/ holds mkvextract");
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(goldens()).unwrap();
    for case in cases {
        let input = dir.path().join(format!("{}.mkv", case.name));
        std::fs::write(&input, file(case)).unwrap();
        let mut args = vec![input.to_str().unwrap().to_owned(), "tracks".to_owned()];
        for (number, name) in &case.outputs {
            let path = goldens().join(name);
            args.push(format!("{}:{}", number - 1, path.to_str().unwrap()));
        }

        let output = std::process::Command::new(&mkvextract)
            .args(&args)
            .output()
            .unwrap();
        // 1 is a success with warnings
        assert!(
            matches!(output.status.code(), Some(0 | 1)),
            "{}: {}",
            case.name,
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
