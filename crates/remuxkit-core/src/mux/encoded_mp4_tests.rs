//! The pin of an encode of an MP4 track that the mux feeds: the encode
//! holds what the plain remux of the track plays, no more and no less, at
//! the plain remux's times. Each shape of an edit list is an MP4 file of
//! its own. A picture is held to the plain remux's frames, their times, and
//! each frame's RPU and HDR10+. A sound is held to the plain remux's
//! decoded samples and their start

use std::fs;
use std::path::{Path, PathBuf};

use muxkit::EntryEdits;
use tempfile::TempDir;

use super::encode::Encoding;
use super::encoded_tests::{packets, picture_run, sound_run, ultrafast};
use super::{Mux, MuxError, MuxedTrack, Source, mux};
use crate::backends::ffmpeg::fed_encode::EncodeRun;
use crate::dovi::{Carry, StreamFormat, extract_metadata, plain_carry, write_real_source};
use crate::spec::{AudioCodec, Edit};
use crate::testing::{
    self, Mp4EditShapes, ffmpeg_to_file, mp4_box, mp4_full_box, run_mkvmerge, run_tool,
    with_first_track_shown_a_frame_early,
};

/// The options of each copy ffmpeg makes into MP4. They keep the Dolby
/// Vision record. The video's timescale is 24000, as in the web releases
const COPIED: [&str; 4] = ["-strict", "unofficial", "-video_track_timescale", "24000"];

/// The TrackUID the outputs give the track
const UID: u64 = 0x7E57;

/// An MP4 file in one shape of its edit list, and the number of its track
/// that is muxed
pub(super) struct Shape {
    pub(super) name: &'static str,
    pub(super) file: PathBuf,
    pub(super) number: u64,
}

/// ffmpeg's MP4 `name` in `dir` of the video of `source`, a Matroska file,
/// with `more` options
fn copied_into_mp4(dir: &Path, name: &str, source: &Path, more: &[&str]) -> PathBuf {
    let source = source.to_string_lossy().into_owned();
    let copy = ["-i", &source, "-c", "copy"];

    ffmpeg_to_file(dir, name, &[&copy[..], &COPIED, more].concat())
}

/// Writes into `dir` the synthetic Dolby Vision source of 48 frames with
/// B-frames, each with an RPU and an HDR10+ message of its own, at the
/// microseconds of its 24000/1001 frames. Then the shapes of its video in
/// MP4. `None` without mkvmerge in tools/
pub(super) fn picture_shapes(dir: &Path) -> Option<Vec<Shape>> {
    let ffmpeg = testing::ffmpeg();
    let mkvmerge = testing::dev_tool("mkvmerge")?;
    write_real_source(&ffmpeg, &mkvmerge, dir, &[]);
    let text = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let fine = dir.join("source-us.mkv");
    let microseconds = [
        "-q",
        "-o",
        &text("source-us.mkv"),
        "--timestamp-scale",
        "1000",
        &text("source.hevc"),
    ];
    run_mkvmerge(&mkvmerge, &microseconds);

    let video = copied_into_mp4(dir, "video.mp4", &fine, &[]);
    let shapes = Mp4EditShapes::write(dir, &video, &COPIED, 2, "0.5");
    let early = dir.join("early.mp4");
    let no_edits = fs::read(&shapes.no_edits).unwrap();
    fs::write(&early, with_first_track_shown_a_frame_early(&no_edits)).unwrap();
    let fragments = ["-movflags", "frag_keyframe+empty_moov+default_base_moof"];
    let fragmented = copied_into_mp4(dir, "fragmented.mp4", &fine, &fragments);

    let shape = |name, file| Shape {
        name,
        file,
        number: 1,
    };
    Some(vec![
        shape("no edit list", shapes.no_edits),
        shape("offsets below 0 without an edit list", early),
        shape("one edit from the first frame", shapes.from_first_frame),
        shape("beside primed AAC", shapes.primed),
        shape("beside primed AAC at 44.1 kHz", shapes.primed_44100),
        shape("an edit from inside a group of pictures", shapes.cut),
        shape("an end trim", shapes.end_trimmed),
        shape("an empty edit, then the media", shapes.delayed),
        shape("an empty edit beside primed AAC", shapes.delayed_beside_aac),
        shape("fragments with their decode times", fragmented),
    ])
}

/// `file`, an MP4 whose `moov` comes last, with an `iTunSMPB` that states
/// an encoder delay of `samples` in the `udta` of its `moov`. The `udta`
/// ffmpeg wrote goes: a reader reads the first
fn with_encoder_delay(file: &[u8], samples: u32) -> Vec<u8> {
    let part = |kind: &[u8; 4], text: &str| mp4_box(kind, &[&[0; 4], text.as_bytes()].concat());
    let text = format!(" 00000000 {samples:08X} 00000000 0000000000000000");
    let data = [&[0, 0, 0, 1, 0, 0, 0, 0], text.as_bytes()].concat();
    let item = [
        part(b"mean", "com.apple.iTunes"),
        part(b"name", "iTunSMPB"),
        mp4_box(b"data", &data),
    ];
    let ilst = mp4_box(b"ilst", &mp4_box(b"----", &item.concat()));
    let udta = mp4_box(b"udta", &mp4_full_box(b"meta", 0, 0, &ilst));

    let mut at = 0;
    while at < file.len() {
        let size = u32::from_be_bytes(file[at..at + 4].try_into().unwrap()) as usize;
        if &file[at + 4..at + 8] == b"moov" {
            assert_eq!(at + size, file.len(), "the moov comes last");
            let mut body = Vec::new();
            let mut child = at + 8;
            while child < file.len() {
                let length = u32::from_be_bytes(file[child..child + 4].try_into().unwrap());
                let length = length as usize;
                if &file[child + 4..child + 8] != b"udta" {
                    body.extend_from_slice(&file[child..child + length]);
                }
                child += length;
            }
            body.extend_from_slice(&udta);
            return [&file[..at], &mp4_box(b"moov", &body)[..]].concat();
        }
        at += size;
    }

    panic!("the file has no moov")
}

/// Writes into `dir` the shapes of a sound in MP4: AAC whose edit list
/// cuts the encoder's priming, at 48 kHz and at 44.1 kHz, AAC with an
/// `iTunSMPB` and no edit list, and AAC with neither
pub(super) fn sound_shapes(dir: &Path) -> Vec<Shape> {
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let plain = [
        "-f",
        "lavfi",
        "-i",
        tone,
        "-c:a",
        "aac",
        "-use_editlist",
        "0",
        "-fflags",
        "+bitexact",
    ];
    let neither = ffmpeg_to_file(dir, "aac-neither.mp4", &plain);
    let delayed = dir.join("aac-itunsmpb.mp4");
    fs::write(
        &delayed,
        with_encoder_delay(&fs::read(&neither).unwrap(), 2112),
    )
    .unwrap();
    let primed = |rate: u32, name: &str| {
        let tone = format!("sine=frequency=440:sample_rate={rate}:duration=2");
        ffmpeg_to_file(dir, name, &["-f", "lavfi", "-i", &tone, "-c:a", "aac"])
    };

    let shape = |name, file| Shape {
        name,
        file,
        number: 1,
    };
    vec![
        shape(
            "an edit that cuts the priming",
            primed(48_000, "aac-primed.mp4"),
        ),
        shape(
            "an edit that cuts the priming at 44.1 kHz",
            primed(44_100, "aac-primed-44100.mp4"),
        ),
        shape("an iTunSMPB", delayed),
        shape("neither", neither),
    ]
}

/// The mux of track `number` of the MP4 `file` into `output`, as it is
pub(super) fn plain_job(file: &Path, number: u64, output: &Path) -> Mux {
    Mux {
        sources: vec![Source::Mp4(file.to_owned())],
        output: output.to_owned(),
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number,
            label: "0".to_owned(),
            uid: UID,
            named: None,
            entry: EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        keep_chapters: true,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// The mux of the encode by `run` of track `number` of the MP4 `file` into
/// `output`, with `carry`
pub(super) fn encoded_job(
    file: &Path,
    number: u64,
    output: &Path,
    run: EncodeRun,
    carry: Option<Carry>,
) -> Mux {
    let encoding = Encoding {
        fed_source: 0,
        fed_number: number,
        fed_path: file.to_owned(),
        derived: Vec::new(),
        carry,
        gpu_stream_patch: None,
        ivf_rate: None,
        shown_aspect: None,
        read_alone: None,
        run,
    };
    let plain = plain_job(file, number, output);

    Mux {
        sources: vec![
            Source::Mp4(file.to_owned()),
            Source::Encoded(Box::new(encoding)),
        ],
        tracks: vec![MuxedTrack {
            source: 1,
            number: 1,
            ..plain.tracks[0].clone()
        }],
        ..plain
    }
}

/// The carry of the synthetic source's metadata through an encode fed by
/// the mux. Its frames come with their times from the reader
pub(super) fn fed_carry(dir: &TempDir, file: &Path, number: u64) -> Carry {
    Carry {
        source: file.to_owned(),
        track: number,
        encoded: None,
        output: None,
        output_format: StreamFormat::Matroska,
        timestamps: None,
        ..plain_carry(dir)
    }
}

fn run(job: &Mux) -> Result<Vec<String>, MuxError> {
    let never = std::sync::atomic::AtomicBool::new(false);

    mux(job, &testing::ffmpeg(), &mut |_| {}, &never)
}

/// The samples ffmpeg decodes of the first sound of `file`, each held to
/// the 24 bits that FLAC keeps of a lossy source, and the time of the
/// first, as ffmpeg lists it. ffmpeg's FLAC encoder takes the top 24 bits
/// of each 32-bit sample, as the shift here does
pub(super) fn decoded(file: &Path) -> (Vec<i32>, String) {
    let raw = file.with_extension("raw");
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let args = [
        "-v",
        "error",
        "-y",
        "-i",
        &text(file),
        "-map",
        "0:a:0",
        "-f",
        "s32le",
        &text(&raw),
    ];
    run_tool(&testing::ffmpeg(), &args);
    let bytes = fs::read(&raw).unwrap();
    let samples = (bytes.as_chunks::<4>().0.iter())
        .map(|sample| i32::from_le_bytes(*sample) >> 8)
        .collect();
    let frames = [
        "-v",
        "error",
        "-i",
        &text(file),
        "-map",
        "0:a:0",
        "-f",
        "framemd5",
        "-",
    ];
    let (listed, _) = run_tool(&testing::ffmpeg(), &frames);
    let first = listed
        .lines()
        .find(|line| !line.starts_with('#'))
        .unwrap_or_default();
    let start = first
        .split(',')
        .nth(1)
        .unwrap_or_default()
        .trim()
        .to_owned();

    (samples, start)
}

/// Runs with mkvmerge in tools/. In every shape of an MP4 video's edit
/// list, the mux's x265 encode of the video holds the frames of its plain
/// remux, at their times, each with the RPU and the HDR10+ of its source
/// frame
#[test]
fn an_mp4_picture_encode_holds_the_frames_of_its_plain_remux_in_each_shape() {
    let dir = tempfile::tempdir().unwrap();
    let Some(shapes) = picture_shapes(dir.path()) else {
        return;
    };

    let at = |name: &str| dir.path().join(name);
    let same = |a: &str, b: &str| fs::read(at(a)).unwrap() == fs::read(at(b)).unwrap();
    for (n, shape) in shapes.iter().enumerate() {
        let name = shape.name;
        let plain = at(&format!("plain-{n}.mkv"));
        assert_eq!(
            run(&plain_job(&shape.file, shape.number, &plain)).unwrap(),
            Vec::<String>::new()
        );
        let encoded = at(&format!("encoded-{n}.mkv"));
        let probe = testing::probed(&shape.file);
        let carry = fed_carry(&dir, &shape.file, shape.number);
        let x265 = picture_run(&probe, 0, ultrafast());
        let job = encoded_job(&shape.file, shape.number, &encoded, x265, Some(carry));
        let warnings = run(&job).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(warnings, Vec::<String>::new(), "{name}");

        let times = |file: &Path| {
            let mut times: Vec<_> = packets(file, 1)
                .into_iter()
                .map(|(time, ..)| time)
                .collect();
            times.sort_unstable();
            times
        };
        assert_eq!(times(&encoded), times(&plain), "{name}");
        extract_metadata(dir.path(), &format!("plain-{n}.mkv"), &format!("plain-{n}"));
        extract_metadata(
            dir.path(),
            &format!("encoded-{n}.mkv"),
            &format!("encoded-{n}"),
        );
        let rpus = (format!("encoded-{n}.rpu.bin"), format!("plain-{n}.rpu.bin"));
        assert!(same(&rpus.0, &rpus.1), "{name}: the RPUs");
        let json = (format!("encoded-{n}.json"), format!("plain-{n}.json"));
        assert!(same(&json.0, &json.1), "{name}: the HDR10+");
    }
}

/// In every shape of an MP4 sound's edit list, the mux's FLAC encode of
/// the sound decodes to the samples of its plain remux, from the same time
#[test]
fn an_mp4_sound_encode_plays_what_its_plain_remux_plays_in_each_shape() {
    let dir = tempfile::tempdir().unwrap();
    for (n, shape) in sound_shapes(dir.path()).iter().enumerate() {
        let name = shape.name;
        let plain = dir.path().join(format!("plain-{n}.mkv"));
        run(&plain_job(&shape.file, shape.number, &plain)).unwrap();
        let encoded = dir.path().join(format!("encoded-{n}.mkv"));
        let probe = testing::probed(&shape.file);
        let flac = sound_run(&probe, 0, AudioCodec::Flac);
        run(&encoded_job(
            &shape.file,
            shape.number,
            &encoded,
            flac,
            None,
        ))
        .unwrap();

        let (encoded_samples, encoded_start) = decoded(&encoded);
        let (plain_samples, plain_start) = decoded(&plain);
        assert_eq!(encoded_start, plain_start, "{name}");
        assert_eq!(encoded_samples.len(), plain_samples.len(), "{name}");
        assert!(encoded_samples == plain_samples, "{name}");
    }
}
