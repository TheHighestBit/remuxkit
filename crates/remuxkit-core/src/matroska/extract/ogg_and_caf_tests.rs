use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::ogg::VorbisHeaders;
use super::test_streams::{goldens, tracks_of};
use super::{SourceTrack, extract};
use crate::testing::{self, run_tool};

/// The MD5 of the audio ffmpeg decodes from `file`, as 16-bit samples.
/// The samples a container says to leave out are kept
fn decoded_md5(file: &Path) -> String {
    let file = file.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-flags2",
        "+skip_manual",
        "-i",
        file,
        "-map",
        "0:a",
        "-f",
        "md5",
        "-",
    ];
    let (md5, errors) = run_tool(&testing::ffmpeg(), &args);
    assert_eq!(errors, "", "{file} decodes without an error");

    md5
}

/// Extracts the audio track of the clip `clip` to a file named `name`.
/// Asserts that its packets decode to the clip's samples, and returns its
/// bytes
fn extracted_clip(clip: &str, name: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let source = goldens().join(clip);
    let extraction = tracks_of(&source, [(1, dir.path().join(name))]);
    let warnings = extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");

    let written = dir.path().join(name);
    assert_eq!(decoded_md5(&written), decoded_md5(&source), "{clip}");

    std::fs::read(written).unwrap()
}

/// The pages of an Ogg file: each one's flags and granule position
fn ogg_pages(file: &[u8]) -> Vec<(u8, u64)> {
    let mut pages = Vec::new();
    let mut at = 0;
    while at + 27 <= file.len() {
        assert_eq!(&file[at..at + 4], b"OggS");
        let granule = u64::from_le_bytes(file[at + 6..at + 14].try_into().unwrap());
        let segments = usize::from(file[at + 26]);
        let body: usize = (file[at + 27..at + 27 + segments].iter())
            .map(|&lacing| usize::from(lacing))
            .sum();
        pages.push((file[at + 5], granule));
        at += 27 + segments + body;
    }

    pages
}

#[test]
fn opus_decodes_to_its_samples_with_the_padding_cut() {
    let file = extracted_clip("opus.mkv", "out.opus");
    let pages = ogg_pages(&file);
    // the head on a page that starts the stream, the tags on their own
    assert_eq!(pages[..2], [(0x02, 0), (0x00, 0)]);
    let (flags, last) = *pages.last().unwrap();
    assert_eq!(flags, 0x04, "the last page ends the stream");
    // 312 samples of pre-skip, a second at 48 kHz
    assert_eq!(last, 312 + 48_000);
    let tags = file
        .windows(16)
        .position(|w| w == b"OpusTags\x08\0\0\0remu");
    assert!(tags.is_some(), "the tags name remuxkit");
}

#[test]
fn vorbis_decodes_to_its_samples_with_the_padding_cut() {
    let file = extracted_clip("vorbis.mkv", "out.ogg");
    let pages = ogg_pages(&file);
    assert_eq!(pages[0], (0x02, 0));
    let granules: Vec<u64> = pages.iter().map(|&(_, granule)| granule).collect();
    assert!(granules.is_sorted(), "{granules:?}");
    // a second at 44.1 kHz
    assert_eq!(*pages.last().unwrap(), (0x04, 44_100));
}

#[test]
fn alac_decodes_to_its_samples() {
    let file = extracted_clip("alac.mkv", "out.caf");
    assert_eq!(&file[..4], b"caff");
    let table = file.windows(4).position(|w| w == b"pakt").unwrap();
    let data = file.windows(4).position(|w| w == b"data").unwrap();
    assert!(table < data, "the packet table fits ahead of the data");
    // a second at 8 kHz
    let valid = u64::from_be_bytes(file[table + 20..table + 28].try_into().unwrap());
    assert_eq!(valid, 8000);
}

#[test]
fn vorbis_short_and_long_blocks_are_told_apart() {
    let dir = tempfile::tempdir().unwrap();
    let source = goldens().join("vorbis.mkv");
    let written = dir.path().join("out.ogg");
    let extraction = tracks_of(&source, [(1, written.clone())]);
    extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();

    let start = crate::matroska::read_track_start(&source, 1, 0).unwrap();
    let track = SourceTrack::from_entry(&start.entry).unwrap();
    let headers = VorbisHeaders::parse(track.codec_private.as_deref().unwrap()).unwrap();
    let mut pages = ogg::reading::PacketReader::new(std::fs::File::open(&written).unwrap());
    let mut sizes = Vec::new();
    while let Some(packet) = pages.read_packet().unwrap() {
        // the three headers first
        if packet.data[0] & 1 == 0 {
            sizes.push(headers.block_size(&packet.data).unwrap());
        }
    }
    assert!(sizes.contains(&256) && sizes.contains(&2048), "{sizes:?}");

    // ffmpeg reads the block sizes itself: each packet after the first
    // lasts a quarter of its block and of the one before. The last is cut
    // to the final granule
    let file = written.to_str().unwrap();
    let args = [
        "-v",
        "error",
        "-show_entries",
        "packet=duration",
        "-of",
        "csv=p=0",
        file,
    ];
    let (listing, _) = run_tool(&testing::ffprobe(), &args);
    let durations: Vec<u64> = (listing.lines())
        .map(|line| line.trim_end_matches(',').parse().unwrap())
        .collect();
    let expected: Vec<u64> = sizes
        .windows(2)
        .map(|pair| (pair[0] + pair[1]) / 4)
        .collect();
    let last = durations.len() - 1;
    assert_eq!(durations[1..last], expected[..last - 1]);
}
