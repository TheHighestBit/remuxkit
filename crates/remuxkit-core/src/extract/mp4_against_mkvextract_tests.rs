use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use super::test_streams::{ogg_pages, with_a_zero_byte_ahead_of_each_access_unit};
use super::{SourceContainer, SourceExtraction, TrackExtraction, TrackFile, extract};
use crate::dovi::write_real_source;
use crate::fel::compose_track_tests::DualLayerSource;
use crate::mp4::{MatroskaEntry, MediaFacts, Move, Movie, TrackClock};
use crate::testing::{
    self, Mp4File, Mp4Sample, Mp4Track, dev_tool, ffmpeg_to_file, run_mkvmerge, run_tool,
    timed_text_entry, timed_text_sample, tone_inputs,
};

/// How an extracted file may differ from mkvextract's of mkvmerge's
/// Matroska of the same track
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Difference {
    /// None: the two files are the same bytes
    Same,
    /// mkvextract writes no zero byte ahead of an HEVC access unit's start
    /// code, which H.265 B.2.2 asks for. The units and their order are
    /// mkvextract's
    ZeroByteAheadOfAccessUnits,
    /// The reader keeps `tx3g` italics as `<i>` and `</i>`, which mkvmerge
    /// drops. The cues and their times are mkvmerge's, but for the end of
    /// the last cue. mkvmerge gives the last sample the average duration of
    /// the others. The reader gives it its own
    Italics,
    /// mkvextract does not give the samples back. mkvmerge's ALAC
    /// CodecPrivate runs to the end of the sample entry, over the boxes
    /// after the `alac` box, and mkvextract refuses it: "ALAC private data
    /// size mismatch". mkvmerge writes TrueHD and some PCM as `A_QUICKTIME`,
    /// and big-endian `in24` as little-endian. The extracted file decodes
    /// as the source's track does
    DecodesAsTheSource,
    /// The OpusHead is version 1, where mkvmerge copies version 0 out of
    /// `dOps`. The OpusTags name remuxkit, and the stream's serial number
    /// is the track's. mkvextract writes its own. The pages of audio are
    /// mkvextract's, granules and all
    OpusHeadVersion,
}

/// The tools of the comparison, when the repo's `tools/` holds them
struct Tools {
    mkvmerge: PathBuf,
    mkvextract: PathBuf,
}

impl Tools {
    fn found() -> Option<Tools> {
        Some(Tools {
            mkvmerge: dev_tool("mkvmerge")?,
            mkvextract: dev_tool("mkvextract")?,
        })
    }
}

/// remuxkit's extraction of the track at `place` of the MP4 `input` to
/// `path`. Its times move as mkvmerge moves the track it reads alone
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
            file: TrackFile::OfCodec,
        }],
        attachments: Vec::new(),
    };

    let warnings = extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
}

/// mkvextract's extraction to `path` of the track at `place` of mkvmerge's
/// Matroska of the MP4 `input`, the track alone, made in `dir`
fn extracted_by_mkvextract(tools: &Tools, input: &Path, place: usize, path: &Path, dir: &Path) {
    let mut file = BufReader::new(File::open(input).unwrap());
    let movie = Movie::read(&mut file).unwrap();
    let entry = MatroskaEntry::read(&movie, &movie.tracks[place], &mut file).unwrap();
    let matroska = dir.join(format!("mkvmerge-{place}.mkv"));
    let (matroska_text, input_text) = (matroska.to_string_lossy(), input.to_string_lossy());
    let id = place.to_string();
    let only = match entry.media {
        MediaFacts::Video(_) => ["-A", "-S", "--video-tracks", &id],
        MediaFacts::Audio(_) => ["-D", "-S", "--audio-tracks", &id],
        MediaFacts::Subtitles => ["-D", "-A", "--subtitle-tracks", &id],
    };
    let options = ["-q", "--no-chapters", "-M", "-o", &matroska_text];
    run_mkvmerge(
        &tools.mkvmerge,
        &[&options[..], &only, &[&input_text]].concat(),
    );

    let output = format!("0:{}", path.display());
    let done = std::process::Command::new(&tools.mkvextract)
        .args([&*matroska_text, "tracks", &output])
        .output()
        .unwrap();
    // 1 is a success with warnings
    assert!(
        matches!(done.status.code(), Some(0 | 1)),
        "{}",
        String::from_utf8_lossy(&done.stdout)
    );
}

/// Asserts that remuxkit extracts the track at `place` of `input` as
/// mkvextract extracts it from mkvmerge's Matroska, but for `difference`.
/// The files take the extension `ext`
fn assert_extracted_as_mkvextract(
    tools: &Tools,
    input: &Path,
    place: usize,
    ext: &str,
    difference: Difference,
) {
    let dir = input.parent().unwrap();
    let stem = input.file_stem().unwrap().to_string_lossy();
    let ours = dir.join(format!("{stem}-{place}-ours.{ext}"));
    let theirs = dir.join(format!("{stem}-{place}-mkvextract.{ext}"));
    extracted_by_remuxkit(input, place, &ours);
    if difference == Difference::DecodesAsTheSource {
        let decoded = |path: &Path, stream: usize| {
            let path = path.to_string_lossy();
            let map = format!("0:{stream}");
            let args = ["-v", "error", "-i", &path, "-map", &map, "-f", "md5", "-"];
            run_tool(&testing::ffmpeg(), &args).0
        };
        assert_eq!(
            decoded(&ours, 0),
            decoded(input, place),
            "{}",
            input.display()
        );
        return;
    }

    extracted_by_mkvextract(tools, input, place, &theirs, dir);

    let (ours, theirs) = (fs::read(&ours).unwrap(), fs::read(&theirs).unwrap());
    let at = format!("{} track {place}", input.display());
    match difference {
        Difference::Same => assert!(
            ours == theirs,
            "{at}: {} bytes against mkvextract's {}",
            ours.len(),
            theirs.len()
        ),
        Difference::ZeroByteAheadOfAccessUnits => {
            let theirs = with_a_zero_byte_ahead_of_each_access_unit(&theirs);
            assert!(
                ours == theirs,
                "{at}: {} bytes against mkvextract's {} with the zero bytes",
                ours.len(),
                theirs.len()
            );
        }
        Difference::Italics => {
            let plain = String::from_utf8_lossy(&ours)
                .replace("<i>", "")
                .replace("</i>", "");
            let (mut ours, theirs) = (cues(&plain), cues(&String::from_utf8_lossy(&theirs)));
            if let (Some(last), Some(their_last)) = (ours.last_mut(), theirs.last()) {
                last.1 = their_last.1.clone();
            }
            assert_eq!(ours, theirs, "{at}");
        }
        Difference::OpusHeadVersion => {
            let (ours, theirs) = (ogg_pages(&ours), ogg_pages(&theirs));
            assert_eq!(ours.len(), theirs.len(), "{at}");
            let mut head = ours[0].packets.clone();
            assert_eq!(head[8], 1, "{at}");
            head[8] = 0;
            assert_eq!(head, theirs[0].packets, "{at}");
            assert_eq!(ours[2..], theirs[2..], "{at}");
        }
        Difference::DecodesAsTheSource => unreachable!("compared above"),
    }
}

/// The cues of SRT `text`: each start, end and text
fn cues(text: &str) -> Vec<(String, String, String)> {
    let text = text.replace("\r\n", "\n");
    let blocks = text.split("\n\n").filter(|block| !block.trim().is_empty());

    blocks
        .map(|block| {
            let (_, rest) = block.split_once('\n').unwrap();
            let (times, text) = rest.split_once('\n').unwrap();
            let (start, end) = times.split_once(" --> ").unwrap();
            (start.to_owned(), end.to_owned(), text.to_owned())
        })
        .collect()
}

#[test]
fn video_in_mp4_is_extracted_as_mkvextract_extracts_it() {
    let Some(tools) = Tools::found() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let picture = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24000/1001",
        "-frames:v",
        "48",
    ];
    let hevc = Difference::ZeroByteAheadOfAccessUnits;
    let cases: [(&str, &[&str], &str, Difference); 3] = [
        (
            "hevc.mp4",
            &[
                "-c:v",
                "libx265",
                "-preset",
                "ultrafast",
                "-x265-params",
                "log-level=error:keyint=12:min-keyint=12:bframes=3",
            ],
            "hevc",
            hevc,
        ),
        (
            "av1.mp4",
            &["-c:v", "libsvtav1", "-preset", "12", "-g", "12"],
            "ivf",
            Difference::Same,
        ),
        (
            "mpeg2.mp4",
            &["-c:v", "mpeg2video", "-g", "6", "-bf", "2"],
            "mpg",
            Difference::Same,
        ),
    ];
    for (name, codec, ext, difference) in cases {
        let input = ffmpeg_to_file(dir.path(), name, &[&picture[..], codec].concat());
        assert_extracted_as_mkvextract(&tools, &input, 0, ext, difference);
    }

    // Dolby Vision profile 8, its record a `dvvC`, and profile 7 with its
    // enhancement layer in band
    let ffmpeg = testing::ffmpeg();
    write_real_source(&ffmpeg, &tools.mkvmerge, dir.path(), &[]);
    let source = dir.path().join("source.mkv").to_string_lossy().into_owned();
    let args = ["-i", &source, "-c", "copy", "-strict", "unofficial"];
    let input = ffmpeg_to_file(dir.path(), "p8.mp4", &args);
    assert_extracted_as_mkvextract(&tools, &input, 0, "hevc", hevc);
    let layered = DualLayerSource::write(&ffmpeg, dir.path());
    let layered = layered.path.to_string_lossy().into_owned();
    let input = ffmpeg_to_file(dir.path(), "p7.mp4", &["-i", &layered, "-c", "copy"]);
    assert_extracted_as_mkvextract(&tools, &input, 0, "hevc", hevc);
}

#[test]
fn audio_in_mp4_is_extracted_as_mkvextract_extracts_it() {
    let Some(tools) = Tools::found() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let same = Difference::Same;
    let cases: [(&str, &str, &[&str], &str, Difference); 10] = [
        ("aac.mp4", "stereo", &["-c:a", "aac"], "aac", same),
        ("ac3.mp4", "5.1", &["-c:a", "ac3"], "ac3", same),
        ("eac3.mp4", "5.1", &["-c:a", "eac3"], "eac3", same),
        (
            "dts.mp4",
            "5.1",
            &["-c:a", "dca", "-strict", "experimental"],
            "dts",
            same,
        ),
        ("flac.mp4", "stereo", &["-c:a", "flac"], "flac", same),
        ("mp2.mp4", "stereo", &["-c:a", "mp2"], "mp2", same),
        ("sowt.mov", "stereo", &["-c:a", "pcm_s16le"], "wav", same),
        ("twos.mov", "stereo", &["-c:a", "pcm_s16be"], "wav", same),
        (
            "alac.mp4",
            "stereo",
            &["-c:a", "alac"],
            "caf",
            Difference::DecodesAsTheSource,
        ),
        (
            "opus.mp4",
            "stereo",
            &["-c:a", "libopus"],
            "opus",
            Difference::OpusHeadVersion,
        ),
    ];
    for (name, layout, codec, ext, difference) in cases {
        let source = tone_inputs(1, 48000, layout);
        let args: Vec<&str> = (source.iter().map(String::as_str))
            .chain(codec.iter().copied())
            .collect();
        let input = ffmpeg_to_file(dir.path(), name, &args);
        assert_extracted_as_mkvextract(&tools, &input, 0, ext, difference);
    }
}

#[test]
fn timed_text_in_mp4_is_extracted_as_mkvextract_extracts_it() {
    let Some(tools) = Tools::found() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let samples = [
        (timed_text_sample("", &[]), 200),
        (timed_text_sample("Lyrics", &[(0, 6)]), 700),
        (timed_text_sample("", &[]), 300),
        (
            timed_text_sample("Said off\nscreen", &[(4, 7), (9, 15)]),
            1500,
        ),
        (timed_text_sample("", &[]), 1000),
        (
            timed_text_sample("  Lead and end \t\n  Two  ", &[(0, 6)]),
            600,
        ),
        // the line breaks, and texts that end empty
        (timed_text_sample("Hello\n", &[(0, 6)]), 300),
        (timed_text_sample(" \n ", &[]), 200),
        (timed_text_sample("a \rb", &[]), 400),
        (timed_text_sample("end\r\n", &[]), 300),
        (timed_text_sample("\n\n", &[]), 200),
        (timed_text_sample("   ", &[]), 200),
        (timed_text_sample("Last", &[]), 450),
    ];
    let samples = (samples.iter())
        .map(|(bytes, ms)| Mp4Sample::new(bytes, *ms))
        .collect();
    let mut track = Mp4Track::new(1, b"sbtl", timed_text_entry(), 1000, samples);
    track.width = 320;
    track.height = 60;
    let input = dir.path().join("text.mp4");
    fs::write(&input, Mp4File::new(vec![track]).bytes()).unwrap();
    assert_extracted_as_mkvextract(&tools, &input, 0, "srt", Difference::Italics);

    // ffmpeg's timed text, at its timescale of 1000 beside video
    let cues = dir.path().join("in.srt");
    let srt = concat!(
        "1\n00:00:00,200 --> 00:00:00,900\n<i>One</i> two\n\n",
        "2\n00:00:01,100 --> 00:00:01,633\nThree\n",
    );
    fs::write(&cues, srt).unwrap();
    let cues = cues.to_string_lossy().into_owned();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24000/1001",
        "-i",
        &cues,
        "-frames:v",
        "48",
        "-c:v",
        "mpeg4",
        "-c:s",
        "mov_text",
    ];
    let input = ffmpeg_to_file(dir.path(), "beside-video.mp4", &args);
    assert_extracted_as_mkvextract(&tools, &input, 1, "srt", Difference::Italics);
}

#[test]
fn the_tracks_mkvmerge_mislabels_are_extracted_as_their_samples_decode() {
    let Some(tools) = Tools::found() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        ("truehd.mp4", "truehd", "thd"),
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
        let decodes = Difference::DecodesAsTheSource;
        assert_extracted_as_mkvextract(&tools, &input, 0, ext, decodes);
    }
}
