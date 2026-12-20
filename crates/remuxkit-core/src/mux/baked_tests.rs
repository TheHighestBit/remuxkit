//! The mux of a stream that a bake wrote ahead of it: the stream's pictures
//! at the times its times file lists, moved as the plain remux of the
//! bake's source moves that source's frames; the entry of the source track
//! with the stream's codec and the bake's static values; a GPU patch and
//! the track's file; the failures of a stream that is not whole; and the
//! read of the stream a packet ahead of the mux

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;

use muxkit::ebml::children;
use muxkit::testing::{simple_tag, tag, track_entry};
use muxkit::{EntryEdits, Packet, TrackEntry, id};

use super::baked::open_baked_stream;
use super::encoded::EncodedRead;
use super::encoded_tests::{entry_of, job, packets, picture_and_sound};
use super::hevc_access_units_tests::bare_hevc_job;
use super::one_track::OneTrackFile;
use super::tests::{self, pictures, run, text};
use super::{
    BAKED_TRACK_NUMBER, BakedStream, Baking, BareHevc, Mux, MuxError, MuxedTrack, Source, mux,
};
use crate::dovi::GpuStreamPatchInTheMux;
use crate::fel::frame_times::write_frame_times;
use crate::gpu_stream::tests::P3_1000_PATCH;
use crate::probe::Hdr10Info;
use crate::spec::VideoCodec;
use crate::testing::{self, Element, cluster, hevc_source, matroska, run_tool, simple_block};
use crate::watched::Watch;

/// How a message names the track the bake read
pub(super) const LABEL: &str = "video #0";

/// The TrackUIDs the outputs give their tracks. The baked track keeps the
/// source track's
pub(super) const SOURCE_UID: u64 = 0xBA4E;
pub(super) const SOUND_UID: u64 = 0x50D;

/// The nanoseconds of a millisecond
const NANOS_PER_MILLI: u64 = 1_000_000;

/// x265's bare stream `name` in `dir` of `hevc_source`'s 48 frames of
/// 128x72, with B-frames. `filters` run on the picture first
pub(super) fn baked_stream(dir: &Path, name: &str, filters: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let x265 = "keyint=24:min-keyint=24:bframes=3:log-level=error";
    let options = ["-x265-params", x265, "-f", "hevc"];
    hevc_source(&testing::ffmpeg(), filters, &options, &path);

    path
}

/// The times file `name` in `dir` that lists `times`, in nanoseconds
pub(super) fn times_file(dir: &Path, name: &str, times: &[u64]) -> PathBuf {
    let path = dir.join(name);
    write_frame_times(&path, times).unwrap();

    path
}

/// The bare HEVC stream `path`, timed by the times file `times`
pub(super) fn hevc(path: PathBuf, times: PathBuf) -> BakedStream {
    BakedStream::Hevc(BareHevc {
        path,
        dolby_vision_records: BTreeMap::new(),
        times: Some(times),
    })
}

/// The bake of track `number` of `path`, the source at `source`, into
/// `stream`. It carries and patches nothing, and its static values are
/// none
pub(super) fn baking(source: usize, number: u64, path: &Path, stream: BakedStream) -> Baking {
    Baking {
        fed_source: source,
        fed_number: number,
        fed_path: path.to_owned(),
        label: LABEL.to_owned(),
        stream,
        carry: None,
        gpu_stream_patch: None,
        static_hdr10: Hdr10Info::default(),
        ivf_rate: None,
        shown_aspect: None,
        settings_tag: None,
    }
}

/// The track of `number` of the source at `source`, which the output keeps
/// under `uid`. Nothing in the source names it
pub(super) fn kept(source: usize, number: u64, uid: u64) -> MuxedTrack {
    MuxedTrack {
        source,
        number,
        label: number.to_string(),
        uid,
        named: None,
        entry: EntryEdits::default(),
        sync: None,
        alone: false,
        tap: None,
        conversion: None,
    }
}

/// The track of the bake that is the source at `source`, which keeps the
/// source track's UID
pub(super) fn baked(source: usize) -> MuxedTrack {
    kept(source, BAKED_TRACK_NUMBER, SOURCE_UID)
}

/// The times listed in milliseconds as nanoseconds
pub(super) fn in_nanos(millis: &[u64]) -> Vec<u64> {
    millis
        .iter()
        .map(|millis| millis * NANOS_PER_MILLI)
        .collect()
}

/// Each picture of the first video track of the Matroska file `file`, in
/// the order shown: its time in milliseconds and the MD5 of its picture
fn shown(file: &Path) -> Vec<(u64, String)> {
    let file = file.to_string_lossy();
    #[rustfmt::skip]
    let args = [
        "-v", "error", "-i", &file, "-map", "0:v:0", "-fps_mode", "passthrough",
        "-enc_time_base", "1/1000", "-f", "framemd5", "-",
    ];
    let (listed, _) = run_tool(&testing::ffmpeg(), &args);
    let lines = listed.lines().filter(|line| !line.starts_with('#'));

    lines
        .map(|line| {
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            (fields[2].parse().unwrap(), fields[5].to_owned())
        })
        .collect()
}

/// The sorted times of the blocks of track `number` of `file`, in
/// milliseconds
pub(super) fn times_of(file: &Path, number: u64) -> Vec<u64> {
    let mut times: Vec<u64> = (packets(file, number).iter())
        .map(|(time, ..)| time.as_millis() as u64)
        .collect();
    times.sort_unstable();

    times
}

/// The mux of the bare stream `stream` alone, which times it by its frames,
/// into `alone.mkv` beside it
fn stream_alone(stream: &Path) -> Mux {
    let job = Mux {
        output: stream.with_file_name("alone.mkv"),
        ..bare_hevc_job(stream.to_owned(), 1 << 30)
    };
    run(&job).unwrap();

    job
}

/// A float of 4 bytes, as Matroska stores a luminance and a chromaticity
fn float(id: u32, value: f32) -> Element {
    Element::Data(id, value.to_be_bytes().to_vec())
}

/// The Colour master of a source's video, with its static values: a MaxCLL
/// of 4000, a MaxFALL of 1000, and a display from 0.005 to 4000 nits, red
/// at x 0.708
fn source_colour() -> Element {
    let mastering = vec![
        float(id::PRIMARY_R_CHROMATICITY_X, 0.708),
        float(id::LUMINANCE_MAX, 4000.0),
        float(id::LUMINANCE_MIN, 0.005),
    ];
    Element::Master(
        id::COLOUR,
        vec![
            Element::uint(id::MATRIX_COEFFICIENTS, 9),
            Element::uint(id::TRANSFER_CHARACTERISTICS, 16),
            Element::uint(id::PRIMARIES, 9),
            Element::uint(id::MAX_CLL, 4000),
            Element::uint(id::MAX_FALL, 1000),
            Element::Master(id::MASTERING_METADATA, mastering),
        ],
    )
}

/// The tag of the video of `described_source`
fn video_tag() -> Element {
    let targets = vec![Element::uint(id::TAG_TRACK_UID, SOURCE_UID)];

    tag(targets, &[("TITLE", "the video")])
}

/// A Matroska source of a video track of 128x72 shown at 256x72, under
/// `SOURCE_UID`, with a name, two languages, three flags, `source_colour`
/// and `video_tag`, and a sound track. Each has a frame
fn described_source(dir: &Path) -> PathBuf {
    let video = Element::Master(
        id::VIDEO,
        vec![
            Element::uint(id::PIXEL_WIDTH, 128),
            Element::uint(id::PIXEL_HEIGHT, 72),
            Element::uint(id::DISPLAY_WIDTH, 256),
            Element::uint(id::DISPLAY_HEIGHT, 72),
            source_colour(),
        ],
    );
    let described = vec![
        text(id::NAME, "Feature"),
        text(id::LANGUAGE, "fre"),
        text(id::LANGUAGE_BCP47, "fr"),
        Element::uint(id::FLAG_DEFAULT, 0),
        Element::uint(id::FLAG_FORCED, 1),
        Element::uint(id::FLAG_ORIGINAL, 1),
        video,
    ];
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            tests::entry(1, SOURCE_UID, 1, "V_MPEGH/ISO/HEVC", described),
            tests::entry(2, SOUND_UID, 2, "A_AC3", Vec::new()),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, b"a frame"),
        simple_block(2, 0, b"a sound"),
    ];
    let tags = Element::Master(id::TAGS, vec![video_tag()]);
    let path = dir.join("described.mkv");
    fs::write(
        &path,
        matroska(vec![tests::info(None), tracks, tags, cluster(0, blocks)]),
    )
    .unwrap();

    path
}

/// The data of each field of `data`, a master's, by its ID
fn fields(data: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let fields = children(data).unwrap();

    fields
        .iter()
        .map(|f| (f.header.id, f.data.to_vec()))
        .collect()
}

/// The data of field `id` of `fields`
fn field(fields: &[(u32, Vec<u8>)], id: u32) -> Option<&[u8]> {
    let found = fields.iter().find(|(field, _)| *field == id);

    found.map(|(_, data)| data.as_slice())
}

/// The bake's static values: a MaxCLL of 1000, no MaxFALL, and a display
/// from 0.0001 to 1000 nits
fn baked_values() -> Hdr10Info {
    Hdr10Info {
        max_cll: Some(1000),
        max_fall: None,
        min_luminance: Some(0.0001),
        max_luminance: Some(1000.0),
        mastering_primaries: None,
    }
}

/// The Colour master `source_colour` becomes under `baked_values`
fn baked_colour() -> Element {
    let mastering = vec![
        float(id::PRIMARY_R_CHROMATICITY_X, 0.708),
        float(id::LUMINANCE_MAX, 1000.0),
        float(id::LUMINANCE_MIN, 0.0001),
    ];
    Element::Master(
        id::COLOUR,
        vec![
            Element::uint(id::MATRIX_COEFFICIENTS, 9),
            Element::uint(id::TRANSFER_CHARACTERISTICS, 16),
            Element::uint(id::PRIMARIES, 9),
            Element::uint(id::MAX_CLL, 1000),
            Element::Master(id::MASTERING_METADATA, mastering),
        ],
    )
}

/// The output of a bake beside a sound holds the stream's pictures in the
/// order shown, each at the time the times file lists for it: from 1 s, 40
/// ms apart, with five frames' gap after the 30th. The sound is as its
/// plain remux has it
#[test]
fn a_baked_stream_holds_its_pictures_at_the_listed_times_beside_a_sound() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48)
        .map(|k| 1000 + 40 * k + if k >= 30 { 200 } else { 0 })
        .collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = baking(0, 1, &input, hevc(stream.clone(), times));
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(input.clone()),
            Source::Baked(Box::new(bake)),
        ],
        vec![baked(1), kept(0, 2, SOUND_UID)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let expected: Vec<(u64, String)> = listed.into_iter().zip(pictures(&stream)).collect();
    assert_eq!(shown(&job.output), expected);
    let plain = Mux {
        output: dir.path().join("plain.mkv"),
        ..self::job(
            dir.path(),
            vec![Source::Matroska(input)],
            vec![kept(0, 1, SOURCE_UID), kept(0, 2, SOUND_UID)],
        )
    };
    run(&plain).unwrap();
    assert_eq!(packets(&job.output, 2), packets(&plain.output, 2));
}

/// The baked track's entry is the source track's: its name, languages,
/// flags, UID and display size, and its Colour with the bake's static
/// values in the fields the source states. A field the bake has no value
/// of goes. The codec's fields are the stream's. The source track's tag
/// names the baked track
#[test]
fn a_baked_entry_is_the_source_tracks_with_the_streams_codec_and_the_bakes_values() {
    let dir = tempfile::tempdir().unwrap();
    let input = described_source(dir.path());
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = Baking {
        static_hdr10: baked_values(),
        ..baking(0, 1, &input, hevc(stream.clone(), times))
    };
    let named = MuxedTrack {
        named: Some(SOURCE_UID),
        ..baked(1)
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
        vec![named],
    );
    run(&job).unwrap();

    // the muxer adds its statistics to the tag
    let tags = tests::output(&job).tags().map(|tags| tags.data().to_vec());
    let tags = tags.unwrap_or_default();
    let named = Element::Master(
        id::TARGETS,
        vec![Element::uint(id::TAG_TRACK_UID, SOURCE_UID)],
    );
    let titled = simple_tag("TITLE", "the video");
    for kept in [named.bytes(), titled.bytes()] {
        assert!(tags.windows(kept.len()).any(|bytes| bytes == kept));
    }

    let entry = entry_of(&job.output, 1);
    let alone = entry_of(&stream_alone(&stream).output, 1);
    let entry_fields = fields(entry.data());
    let expected = [
        (id::TRACK_UID, SOURCE_UID.to_be_bytes()[6..].to_vec()),
        (id::NAME, b"Feature".to_vec()),
        (id::LANGUAGE, b"fre".to_vec()),
        (id::LANGUAGE_BCP47, b"fr".to_vec()),
        (id::FLAG_DEFAULT, vec![0]),
        (id::FLAG_FORCED, vec![1]),
        (id::FLAG_ORIGINAL, vec![1]),
        (id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
    ];
    for (id, data) in expected {
        assert_eq!(field(&entry_fields, id), Some(&data[..]), "{id:#x}");
    }

    for left_out in [id::FLAG_COMMENTARY, id::FLAG_HEARING_IMPAIRED] {
        assert_eq!(field(&entry_fields, left_out), None, "{left_out:#x}");
    }

    assert_eq!(entry.codec_private(), alone.codec_private());
    assert_eq!(entry.default_duration(), alone.default_duration());
    let video = fields(entry.child(id::VIDEO).unwrap());
    let shown_at = [
        (id::PIXEL_WIDTH, 128u8),
        (id::PIXEL_HEIGHT, 72),
        (id::DISPLAY_HEIGHT, 72),
    ];
    for (id, value) in shown_at {
        assert_eq!(field(&video, id), Some(&[value][..]), "{id:#x}");
    }

    assert_eq!(field(&video, id::DISPLAY_WIDTH), Some(&[1, 0][..]));
    let colour = field(&video, id::COLOUR).unwrap();
    assert_eq!(colour, baked_colour().data());
}

/// A bake that scaled the picture shows it at the aspect the plan gives,
/// as an aspect ratio. The stream's frames hold no aspect of their own
#[test]
fn a_scaled_baked_picture_is_shown_at_the_plans_aspect() {
    let dir = tempfile::tempdir().unwrap();
    let input = described_source(dir.path());
    let stream = baked_stream(dir.path(), "baked.hevc", &["scale=64:36"]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = Baking {
        shown_aspect: Some((32, 9)),
        ..baking(0, 1, &input, hevc(stream, times))
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
        vec![baked(1)],
    );
    run(&job).unwrap();

    let entry = entry_of(&job.output, 1);
    let video = fields(entry.child(id::VIDEO).unwrap());
    let sizes = [
        (id::PIXEL_WIDTH, 64u8),
        (id::PIXEL_HEIGHT, 36),
        (id::DISPLAY_WIDTH, 32),
        (id::DISPLAY_HEIGHT, 9),
        (id::DISPLAY_UNIT, 3),
    ];
    for (id, value) in sizes {
        assert_eq!(field(&video, id), Some(&[value][..]), "{id:#x}");
    }
}

/// A Matroska source whose sound's first blocks lie 40 ms before 0, with a
/// video track of a frame every 40 ms from 0. Each frame is `frame`
pub(super) fn sound_before_0(dir: &Path, frame: &[u8]) -> PathBuf {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            tests::entry(1, SOURCE_UID, 1, "V_MPEG4/ISO/ASP", Vec::new()),
            tests::entry(2, SOUND_UID, 2, "A_AC3", Vec::new()),
        ],
    );
    let mut blocks = Vec::new();
    for k in 0..48i16 {
        blocks.push(simple_block(2, 32 * k - 40, b"a sound"));
        blocks.push(simple_block(1, 40 * k, frame));
    }

    let path = dir.join("early.mkv");
    fs::write(
        &path,
        matroska(vec![tests::info(None), tracks, cluster(0, blocks)]),
    )
    .unwrap();

    path
}

/// A source whose sound starts 40 ms before 0 is moved 40 ms later by its
/// plain remux. The baked frames lie where that remux puts their source
/// frames, beside the sound and without it
#[test]
fn a_baked_frame_lies_where_the_plain_remux_puts_its_source_frame() {
    let dir = tempfile::tempdir().unwrap();
    let input = sound_before_0(dir.path(), b"a frame");
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = baking(0, 1, &input, hevc(stream, times));
    let sources = vec![
        Source::Matroska(input.clone()),
        Source::Baked(Box::new(bake)),
    ];
    let plain_sources = vec![Source::Matroska(input)];
    let at = |name: &str| dir.path().join(name);

    let shapes = [
        ("beside the sound", vec![kept(0, 2, SOUND_UID)]),
        ("without the sound", Vec::new()),
    ];
    for (n, (shape, others)) in shapes.into_iter().enumerate() {
        let bake = Mux {
            output: at(&format!("baked-{n}.mkv")),
            ..job(
                dir.path(),
                sources.clone(),
                [vec![baked(1)], others.clone()].concat(),
            )
        };
        run(&bake).unwrap_or_else(|error| panic!("{shape}: {error}"));
        let plain = Mux {
            output: at(&format!("plain-{n}.mkv")),
            ..job(
                dir.path(),
                plain_sources.clone(),
                [vec![kept(0, 1, SOURCE_UID)], others.clone()].concat(),
            )
        };
        run(&plain).unwrap();

        let moved: Vec<u64> = (0..48).map(|k| 40 + 40 * k).collect();
        assert_eq!(times_of(&plain.output, 1), moved, "{shape}");
        assert_eq!(times_of(&bake.output, 1), moved, "{shape}");
        if !others.is_empty() {
            assert_eq!(
                packets(&bake.output, 2),
                packets(&plain.output, 2),
                "{shape}"
            );
        }
    }
}

/// A bake on a GPU that carries nothing dynamic has its frames and its
/// hvcC patched with the static values, as a GPU encode of the mux has.
/// The track's file holds what the output's track holds
#[test]
fn a_gpu_bake_is_patched_and_its_file_holds_the_outputs_track() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = Baking {
        gpu_stream_patch: Some(P3_1000_PATCH),
        ..baking(0, 1, &input, hevc(stream.clone(), times))
    };
    let tapped = MuxedTrack {
        tap: Some(at("tapped.hevc")),
        ..baked(1)
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
        vec![tapped],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let alone = stream_alone(&stream);
    let own_entry = entry_of(&alone.output, 1);
    let mut patch = GpuStreamPatchInTheMux::new(P3_1000_PATCH, VideoCodec::Hevc);
    let own_private = own_entry.codec_private().unwrap();
    let private = patch.encoded_codec_private(own_private).unwrap();
    let private = private.unwrap_or_else(|| own_private.to_vec());
    assert_eq!(entry_of(&job.output, 1).codec_private(), Some(&private[..]));
    let patched: Vec<(bool, Vec<u8>)> = (packets(&alone.output, 1).into_iter())
        .map(|(_, key, frame)| (key, patch.rewrite(&frame).unwrap().to_vec()))
        .collect();
    let written: Vec<(bool, Vec<u8>)> = (packets(&job.output, 1).into_iter())
        .map(|(_, key, frame)| (key, frame))
        .collect();
    assert_eq!(written, patched);
    assert_eq!(times_of(&job.output, 1), listed);

    let again = Mux {
        output: at("again.mkv"),
        ..self::job(
            dir.path(),
            vec![Source::Matroska(job.output.clone())],
            vec![MuxedTrack {
                tap: Some(at("again.hevc")),
                ..kept(0, 1, SOURCE_UID)
            }],
        )
    };
    run(&again).unwrap();
    let tapped = fs::read(at("tapped.hevc")).unwrap();
    assert!(!tapped.is_empty());
    assert_eq!(tapped, fs::read(at("again.hevc")).unwrap());
}

/// The job of a bake of track 1 of `input` into `stream`, timed by
/// `times`, which keeps the baked track alone
fn baked_alone(dir: &Path, input: &Path, stream: PathBuf, times: PathBuf) -> Mux {
    let bake = baking(0, 1, input, hevc(stream, times));

    job(
        dir,
        vec![
            Source::Matroska(input.to_owned()),
            Source::Baked(Box::new(bake)),
        ],
        vec![baked(1)],
    )
}

/// The message of `ended`, a mux that failed
fn failure(ended: Result<Vec<String>, MuxError>) -> String {
    match ended {
        Ok(warnings) => panic!("the mux wrote its output: {warnings:?}"),
        Err(error) => error.to_string(),
    }
}

/// A stream that is not there, one that is empty and one cut short each
/// fail the mux by the track the bake read. The message names no file of
/// the bake's
#[test]
fn a_stream_that_is_not_whole_fails_the_mux_by_the_track_the_bake_read() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    fs::write(at("empty.hevc"), b"").unwrap();
    let whole = fs::read(&stream).unwrap();
    fs::write(at("cut.hevc"), &whole[..whole.len() / 2]).unwrap();

    let streams = [
        ("gone.hevc", "wrote no stream"),
        ("empty.hevc", "cannot be read"),
    ];
    let streams = streams.into_iter().chain([("cut.hevc", "48 frames")]);
    for (name, said) in streams {
        let job = baked_alone(dir.path(), &input, at(name), times.clone());
        let message = failure(run(&job));
        assert!(message.contains(LABEL), "{name}: {message}");
        assert!(message.contains(said), "{name}: {message}");
        assert!(!message.contains(".hevc"), "{name}: {message}");
        assert!(!message.contains("baked.txt"), "{name}: {message}");
    }
}

/// What the read of the stream met and went on from is the job's warning,
/// as it is a mux's of the stream alone: here bytes ahead of the stream's
/// first start code
#[test]
fn what_the_read_of_a_baked_stream_met_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let ahead = [&b"ahead"[..], &fs::read(&stream).unwrap()].concat();
    fs::write(at("ahead.hevc"), ahead).unwrap();
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let job = baked_alone(dir.path(), &input, at("ahead.hevc"), times);

    let warnings = run(&job).unwrap();

    let alone = Mux {
        output: at("alone.mkv"),
        ..bare_hevc_job(at("ahead.hevc"), 1 << 30)
    };
    let alone_warnings = run(&alone).unwrap();
    assert_eq!(alone_warnings.len(), 1, "{alone_warnings:?}");
    assert_eq!(warnings, alone_warnings);
}

/// A cancel while the mux reads the stream ends the mux as cancelled. The
/// stream of noisy pictures takes several reads
#[test]
fn a_mux_of_a_baked_stream_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let noisy = ["scale=1280:720", "noise=alls=60:allf=t"];
    let stream = baked_stream(dir.path(), "baked.hevc", &noisy);
    assert!(fs::metadata(&stream).unwrap().len() > 4 << 20);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let job = baked_alone(dir.path(), &input, stream, times);

    let cancel = AtomicBool::new(false);
    let mut told = |share: f32| {
        if share > 0.0 {
            cancel.store(true, Relaxed);
        }
    };
    let ended = mux(&job, &testing::ffmpeg(), &mut told, &cancel);

    assert!(matches!(ended, Err(MuxError::Cancelled)), "{ended:?}");
}

/// A cancel that the read of a bake's stream hears ends the read as a
/// cancel, not as a stream that does not read. The cancel comes once the
/// read has begun, and the stream of noisy pictures takes several reads
#[test]
fn a_cancel_that_the_read_of_a_baked_stream_hears_is_a_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let noisy = ["scale=1280:720", "noise=alls=60:allf=t"];
    let stream = baked_stream(dir.path(), "baked.hevc", &noisy);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let job = baked_alone(dir.path(), &input, stream.clone(), times);
    let Source::Baked(bake) = &job.sources[1] else {
        unreachable!("the job's second source is the bake");
    };

    let cancel = AtomicBool::new(false);
    let mut progress = |_| {};
    let length = fs::metadata(&stream).unwrap().len();
    let watch = Watch::new(&cancel, length, &mut progress);
    let file = fs::File::open(&stream).unwrap();
    let opened = open_baked_stream(file, length, bake, &watch, job.most_held_bytes).unwrap();
    let mut read = EncodedRead::of_bake(&job, 1, bake, opened, None);
    read.begin_bake(bake, entry_of(&input, 1)).unwrap();
    read.take_returned().unwrap();
    assert!(read.next_packet().is_some());
    cancel.store(true, Relaxed);

    let ended = loop {
        if let Err(error) = read.take_returned() {
            break error;
        }
        assert!(read.next_packet().is_some(), "the read heard no cancel");
    };
    assert!(matches!(ended, MuxError::Cancelled), "{ended:?}");
}

/// The plan gives each track of the output a UID of its own, which verify
/// expects. A baked track whose UID an earlier track of the output has
/// would be given another, so the mux stops
#[test]
fn a_baked_track_whose_uid_an_earlier_track_has_stops_the_mux() {
    let dir = tempfile::tempdir().unwrap();
    let input = picture_and_sound(dir.path(), 2, 2, 0);
    let stream = baked_stream(dir.path(), "baked.hevc", &[]);
    let listed: Vec<u64> = (0..48).map(|k| 40 * k).collect();
    let times = times_file(dir.path(), "baked.txt", &in_nanos(&listed));
    let bake = baking(0, 1, &input, hevc(stream, times));
    let job = job(
        dir.path(),
        vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
        vec![kept(0, 2, SOURCE_UID), baked(1)],
    );

    let expected = format!(
        "track {} has changed since the job was planned",
        baked(1).label
    );
    assert_eq!(failure(run(&job)), expected);
}

/// A stream of `frames` frames of one byte, 40 ms apart, which counts the
/// packets read of it in `read`
struct CountedStream {
    entry: TrackEntry,
    frames: u64,
    read: Rc<Cell<u64>>,
}

impl OneTrackFile for CountedStream {
    fn entry(&self) -> &TrackEntry {
        &self.entry
    }

    fn file_length(&self) -> u64 {
        self.frames
    }

    fn next_time(&mut self) -> Result<Option<Duration>, MuxError> {
        let read = self.read.get();

        Ok((read < self.frames).then(|| Duration::from_millis(40 * read)))
    }

    fn next_packet(&mut self) -> Result<Option<Packet<'_>>, MuxError> {
        let read = self.read.get();
        if read == self.frames {
            return Ok(None);
        }

        self.read.set(read + 1);
        Ok(Some(Packet::new(Duration::from_millis(40 * read), b"f")))
    }

    fn take_warnings(&mut self) -> Vec<String> {
        Vec::new()
    }
}

/// The read of a bake's stream holds a packet ahead of the mux at the
/// most: each look for a packet reads no further while one is ready
#[test]
fn a_baked_stream_is_read_a_packet_ahead_of_the_mux() {
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let video = vec![
        Element::uint(id::TRACK_TYPE, 1),
        text(id::CODEC_ID, "V_MPEG4/ISO/ASP"),
    ];
    let entry = |number| track_entry(number, SOURCE_UID, video.clone()).data();
    let bake = baking(0, 1, &at("in.mkv"), hevc(at("baked.hevc"), at("baked.txt")));
    let job = job(
        dir.path(),
        vec![
            Source::Matroska(at("in.mkv")),
            Source::Baked(Box::new(bake.clone())),
        ],
        vec![baked(1)],
    );
    let read = Rc::new(Cell::new(0));
    let stream = CountedStream {
        entry: TrackEntry::from_source(&entry(BAKED_TRACK_NUMBER)).unwrap(),
        frames: 10,
        read: Rc::clone(&read),
    };
    let mut baked_read = EncodedRead::of_bake(&job, 1, &bake, Box::new(stream), None);
    baked_read
        .begin_bake(&bake, TrackEntry::from_source(&entry(1)).unwrap())
        .unwrap();

    for _ in 0..3 {
        baked_read.take_returned().unwrap();
    }

    assert_eq!(read.get(), 1);
    let taken = baked_read.next_packet().map(|(_, packet)| packet.time);
    assert_eq!(taken, Some(Duration::ZERO));
    baked_read.take_returned().unwrap();
    assert_eq!(read.get(), 2);
}
