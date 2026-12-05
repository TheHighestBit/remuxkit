//! A FLAC track that an encode writes: how long the output says it lasts,
//! and the totals its STREAMINFO states

use std::fs;
use std::path::Path;

use super::encoded_tests::{
    ENCODED_UID, KEPT_UID, encoding, entry_of, job, run, sound_run, track, two_tones,
};
use super::{MuxedTrack, Source};
use crate::spec::{AudioCodec, TrackSync};
use crate::testing::{self, run_tool};

/// The samples the sound track at `stream` among the sound tracks of
/// `file` decodes to. Each of the tests' tones is mono
fn decoded_samples(file: &Path, stream: usize) -> u64 {
    let raw = file.with_extension("raw");
    let (file, raw_text) = (file.to_string_lossy(), raw.to_string_lossy());
    let map = format!("0:a:{stream}");
    let args = [
        "-v", "error", "-i", &file, "-map", &map, "-f", "s16le", &raw_text,
    ];
    run_tool(&testing::ffmpeg(), &args);

    // a mono sample of 16 bits takes two bytes
    fs::metadata(&raw).unwrap().len() / 2
}

/// The samples the STREAMINFO in the FLAC CodecPrivate `private` counts.
/// The STREAMINFO follows `fLaC` and its block's header, and its total is
/// its 36 bits from bit 108 on (the FLAC format, STREAMINFO)
fn total_samples(private: &[u8]) -> u64 {
    let info = &private[8..42];
    let high = u64::from(info[13] & 0x0F);

    (info[14..18].iter()).fold(high, |total, byte| total << 8 | u64::from(*byte))
}

/// A FLAC block states no length, so the output's FLAC track lasts as its
/// samples do: from its first sample to its last. The tone starts at 0
/// and lasts 3 s, and the track's last block holds fewer samples than the
/// rest
#[test]
fn a_flac_encode_lasts_as_long_as_its_samples() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 3);
    let probe = testing::probed(&input);
    let flac = sound_run(&probe, 1, AudioCodec::Flac);
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, flac),
        ],
        vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
    );
    run(&job).unwrap();

    let samples = decoded_samples(&job.output, 1);
    let written = testing::probed(&job.output);
    let lasts = written
        .audio(1)
        .and_then(|sound| sound.common.duration_secs);
    let expected = samples as f64 / 44_100.0;
    assert!(
        lasts.is_some_and(|lasts| (lasts - expected).abs() < 0.001),
        "{lasts:?} for {samples} samples"
    );
}

/// A sync that puts the first frames of a FLAC encode before 0 leaves
/// them out of the track. The STREAMINFO counts the samples of the frames
/// the track holds, which the track decodes to
#[test]
fn the_totals_of_a_synced_flac_encode_are_those_of_the_frames_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let input = two_tones(dir.path(), 3);
    let probe = testing::probed(&input);
    let flac = sound_run(&probe, 1, AudioCodec::Flac);
    let sync = TrackSync {
        shift_ms: -300,
        stretch: None,
    };
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            encoding(0, 2, &input, flac),
        ],
        vec![
            track(0, 1, "0", KEPT_UID),
            MuxedTrack {
                sync: Some(sync),
                ..track(1, 1, "1", ENCODED_UID)
            },
        ],
    );
    run(&job).unwrap();

    let entry = entry_of(&job.output, 2);
    let total = total_samples(entry.codec_private().unwrap());
    let samples = decoded_samples(&job.output, 1);
    let of_the_source = decoded_samples(&input, 1);
    assert!(samples < of_the_source, "{samples} of {of_the_source}");
    assert_eq!(total, samples);
}
