use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::{SourceContainer, SourceExtraction, TrackExtraction, extract};
use crate::mp4::{MatroskaEntry, Move, Movie, TrackClock};
use crate::testing::{self, ffmpeg_to_file, run_tool, tone_inputs};

/// remuxkit's extraction of the track at `place` of the MP4 `input` to
/// `path`. Its times move as the track's own start moves them
fn extracted_by_remuxkit(input: &Path, place: usize, path: &Path) {
    let mut file = BufReader::new(File::open(input).unwrap());
    let movie = Movie::read(&mut file).unwrap();
    let track = &movie.tracks[place];
    let entry = MatroskaEntry::read(&movie, track, &mut file).unwrap();
    let clock = TrackClock::of(track, movie.timescale, entry.packing).unwrap();
    let moved = Move::of_starts(clock.start());
    let extraction = SourceExtraction {
        source: input.to_owned(),
        container: SourceContainer::Mp4 {
            moved_nanos: moved.nanos,
        },
        tracks: vec![TrackExtraction {
            number: entry.track_id.into(),
            label: place.to_string(),
            path: path.to_owned(),
        }],
        attachments: Vec::new(),
    };

    let warnings = extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
}

/// The MD5 of the samples ffmpeg decodes of stream `stream` of `path`
fn decoded(path: &Path, stream: usize) -> String {
    let path = path.to_string_lossy();
    let map = format!("0:{stream}");
    let args = ["-v", "error", "-i", &path, "-map", &map, "-f", "md5", "-"];

    run_tool(&testing::ffmpeg(), &args).0
}

/// The track of an MP4 or a QuickTime file of TrueHD, ALAC or PCM is
/// extracted to a file whose samples decode as the track's do: TrueHD as
/// its access units, ALAC into CAF, and each form of PCM into WAV
#[test]
fn truehd_alac_and_pcm_in_mp4_are_extracted_as_their_samples_decode() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("truehd.mp4", "truehd", "thd"),
        ("alac.mp4", "alac", "caf"),
        ("ipcm.mp4", "pcm_s24le", "wav"),
        ("fpcm.mp4", "pcm_f32le", "wav"),
        ("fl32.mov", "pcm_f32be", "wav"),
        ("fl64.mov", "pcm_f64be", "wav"),
        ("in24.mov", "pcm_s24be", "wav"),
    ];
    for (name, codec, ext) in cases {
        let source = tone_inputs(1, 48000, "stereo");
        let codec = ["-c:a", codec, "-strict", "experimental"];
        let args: Vec<&str> = source.iter().map(String::as_str).chain(codec).collect();
        let input = ffmpeg_to_file(dir.path(), name, &args);
        let extracted = dir.path().join(format!("{name}.{ext}"));
        extracted_by_remuxkit(&input, 0, &extracted);

        assert_eq!(decoded(&extracted, 0), decoded(&input, 0), "{name}");
    }
}
