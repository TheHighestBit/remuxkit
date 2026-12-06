//! A bare HEVC stream of x265's frames, each with an RPU and an HDR10+
//! message of its own, that ends inside one of its last units. A pass of
//! its own reads the stream for its metadata files

use std::fs;
use std::sync::atomic::AtomicBool;

use super::{Conversion, StreamFormat, convert_with_warnings, write_real_source};
use crate::probe::{HdrMetadataFile, hdr10plus_file, rpu_file};
use crate::testing::{self, reading_pass};

/// The bytes of a start code
const START_CODE: [u8; 3] = [0, 0, 1];

/// Wherever the stream ends in its last units, the pass writes an RPU file
/// and an HDR10+ file that read, with an entry for each frame it takes the
/// stream to hold. Where the stream ends inside its last RPU, the frame of
/// the RPU stays. The pass warns of the unit it leaves out, and the frame
/// takes a copy of the RPU of the frame ahead of it
#[test]
fn a_stream_cut_anywhere_in_its_last_units_gives_metadata_files_that_read() {
    let dir = tempfile::tempdir().unwrap();
    write_real_source(&testing::ffmpeg(), dir.path(), &[]);
    let stream = fs::read(dir.path().join("source.hevc")).unwrap();
    let at = |name: &str| dir.path().join(name);
    let conversion = Conversion {
        rpu_out: Some(at("cut.rpu.bin")),
        hdr10plus_out: Some(at("cut.json")),
        ..reading_pass(at("cut.hevc"), StreamFormat::Raw, None)
    };
    // the entries of each file, and what the pass warns of
    let cut_after = |length: usize| {
        fs::write(at("cut.hevc"), &stream[..length]).unwrap();
        let pass = convert_with_warnings(&conversion, &mut |_| {}, &AtomicBool::new(false));
        let warnings = pass.unwrap_or_else(|failure| panic!("{length} bytes: {failure:?}"));
        let rpus = match rpu_file(&at("cut.rpu.bin")) {
            Ok(HdrMetadataFile::Rpu { count, .. }) => count,
            other => panic!("{length} bytes: {other:?}"),
        };
        let frames = match hdr10plus_file(&at("cut.json")) {
            Ok(HdrMetadataFile::Hdr10Plus { count, .. }) => count,
            other => panic!("{length} bytes: {other:?}"),
        };
        assert_eq!(rpus, frames, "{length} bytes");

        (frames, warnings)
    };

    assert_eq!(cut_after(stream.len()), (48, Vec::new()));

    // the stream's last unit is the RPU of its last frame
    let last_start_code = stream.windows(3).rposition(|bytes| bytes == START_CODE);
    let rpu = last_start_code.unwrap() + START_CODE.len();
    assert_eq!(stream[rpu] >> 1, 62);
    for length in rpu + 1..stream.len() {
        let (frames, warnings) = cut_after(length);
        assert_eq!(frames, 48, "{length} bytes");
        let [copied, left_out] = &warnings[..] else {
            panic!("{length} bytes: {warnings:?}");
        };
        let copy_of = "1 frame without an RPU gets a copy of the previous frame's: ";
        assert!(copied.starts_with(copy_of), "{length} bytes: {copied}");
        assert_eq!(
            left_out,
            "the stream ends inside a unit. The unit is left out"
        );
    }

    // the units ahead of it, back into the frames ahead of the last
    for length in rpu - 300..=rpu {
        let (frames, _) = cut_after(length);
        assert!((44..=48).contains(&frames), "{length} bytes: {frames}");
    }
}
