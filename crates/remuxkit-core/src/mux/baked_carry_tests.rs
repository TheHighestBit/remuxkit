//! The carry of a source's metadata into the stream a bake wrote: each
//! frame takes its source frame's RPU and HDR10+, from a Matroska source
//! and from an MP4 one, into HEVC and into AV1. An MP4 file's sound lies
//! where its plain remux puts it, whether the source's video is read for a
//! carry or only counted. These run with mkvmerge in tools/, which writes
//! the source

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::ebml::children;
use muxkit::{BlockAdditionMapping, id};

use super::baked_tests::{SOUND_UID, baked, baking, hevc, kept, times_file, times_of};
use super::conversion_tests::writing_rpus;
use super::encoded_mp4_tests::fed_carry;
use super::encoded_tests::{entry_of, file_order, job, packets};
use super::tests::{pictures, run};
use super::{BakedStream, Baking, IvfFile, Mux, MuxError, MuxedTrack, Source};
use crate::dovi::{
    Carry, Conversion, StreamFormat, block_times, extract_metadata, plain_carry, write_real_source,
    write_real_source_in_gops_of,
};
use crate::mp4::{EditList, Movie};
use crate::spec::VideoCodec;
use crate::testing::av1::plain_av1_ivf;
use crate::testing::{self, beside_primed_aac, ffmpeg_to_file, with_track_edits};

/// The options of each copy ffmpeg makes into MP4. They keep the Dolby
/// Vision record
const COPIED: [&str; 4] = ["-strict", "unofficial", "-video_track_timescale", "24000"];

/// BlockAddIDType of a Dolby Vision record of profile 8 and later
const DVVC: u64 = 0x6476_7643;

/// Writes into `dir` the source of `write_real_source`: 48 frames with
/// B-frames, each with an RPU and an HDR10+ message of its own, as
/// `source.mkv`, and the same frames without the metadata as
/// `plain.hevc`. `None` without mkvmerge in tools/
fn real_source(dir: &Path) -> Option<PathBuf> {
    let mkvmerge = testing::dev_tool("mkvmerge")?;
    write_real_source(&testing::ffmpeg(), &mkvmerge, dir, &[]);

    Some(dir.join("source.mkv"))
}

/// `real_source` in eight GOPs of six frames
fn source_of_eight_gops(dir: &Path) -> Option<PathBuf> {
    let mkvmerge = testing::dev_tool("mkvmerge")?;
    write_real_source_in_gops_of(&testing::ffmpeg(), &mkvmerge, dir, 6);

    Some(dir.join("source.mkv"))
}

/// The carry of the metadata of track 1 of `source.mkv` in `dir` into the
/// frames of a stream on disk. It converts no RPU
fn carry_of(dir: &tempfile::TempDir) -> Carry {
    let source = dir.path().join("source.mkv");
    let frame_duration = entry_of(&source, 1).default_duration();
    Carry {
        encoded: None,
        output: None,
        output_format: StreamFormat::Matroska,
        timestamps: None,
        frame_duration: frame_duration.map(|lasts| lasts.as_nanos() as u64),
        ..plain_carry(dir)
    }
}

/// Whether the files `a` and `b` of `dir` hold the same bytes
fn same(dir: &Path, a: &str, b: &str) -> bool {
    fs::read(dir.join(a)).unwrap() == fs::read(dir.join(b)).unwrap()
}

/// Each frame of the stream a bake wrote of a source with an RPU and an
/// HDR10+ message a frame holds its source frame's, byte for byte, at the
/// source frame's time. Its picture is the stream's. The carry's files of
/// the RPUs and the HDR10+ hold the source's
#[test]
fn a_baked_stream_carries_each_source_frames_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let Some(source) = real_source(dir.path()) else {
        return;
    };
    let at = |name: &str| dir.path().join(name);
    let listed = block_times(&source);
    let times = times_file(dir.path(), "baked.txt", &listed);
    let carry = Carry {
        rpu_out: Some(at("carried.rpu.bin")),
        hdr10plus_out: Some(at("carried.json")),
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &source, hevc(at("plain.hevc"), times))
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(source), Source::Baked(Box::new(bake))],
        vec![baked(1)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert!(same(dir.path(), "carried.rpu.bin", "source.rpu.bin"));
    assert!(same(dir.path(), "carried.json", "source.json"));
    extract_metadata(dir.path(), "out.mkv", "out");
    assert!(same(dir.path(), "out.rpu.bin", "source.rpu.bin"));
    assert!(same(dir.path(), "out.json", "source.json"));
    assert_eq!(block_times(&job.output), listed);
    assert_eq!(pictures(&job.output), pictures(&at("plain.hevc")));
}

/// A baked frame at a time the source has no frame at fails the mux, once
/// the source has ended: the carry has no metadata for it. Here the last
/// frame lies a second past the source's last. The message names the bake
/// of the track
#[test]
fn a_baked_frame_of_no_source_frame_fails_the_mux() {
    let dir = tempfile::tempdir().unwrap();
    let Some(source) = real_source(dir.path()) else {
        return;
    };
    let at = |name: &str| dir.path().join(name);
    let mut listed = block_times(&source);
    if let Some(last) = listed.last_mut() {
        *last += 1_000_000_000;
    }

    let times = times_file(dir.path(), "baked.txt", &listed);
    let carry = Carry {
        baked: true,
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &source, hevc(at("plain.hevc"), times))
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(source), Source::Baked(Box::new(bake))],
        vec![baked(1)],
    );

    let ended = run(&job);
    let Err(MuxError::Carry(reason)) = &ended else {
        panic!("the carry fails the mux: {ended:?}");
    };
    let last = listed.last().unwrap() / 1_000_000;
    let at = format!("0:00:0{}.{:03}", last / 1000, last % 1000);
    let expected =
        format!("the bake of video #0 holds a frame at {at} that the source does not have");
    assert_eq!(reason, &expected);
}

/// The bytes of the frames of track `number` of the Matroska file `file`
fn frame_bytes(file: &Path, number: u64) -> u64 {
    let frames = packets(file, number).into_iter();

    frames.map(|(_, _, frame)| frame.len() as u64).sum()
}

/// The most bytes of track `number` of the Matroska file `file` from one
/// keyframe up to the next keyframe, that keyframe included: what a pass
/// that writes an RPU file into the track holds at the most
fn most_from_keyframe_to_keyframe(file: &Path, number: u64) -> u64 {
    let frames = packets(file, number);
    let keyframes: Vec<usize> = (frames.iter().enumerate())
        .filter(|(_, (_, key, _))| *key)
        .map(|(at, _)| at)
        .collect();
    let bytes = |at: usize| frames.get(at).map_or(0, |(_, _, frame)| frame.len() as u64);
    let ends = keyframes.iter().skip(1).copied().chain([frames.len()]);

    (keyframes.iter().zip(ends))
        .map(|(&start, end)| (start..=end).map(bytes).sum())
        .max()
        .unwrap_or(0)
}

/// The frames of a source that the mux reads only for a bake's carry wait
/// for nothing. The source of eight GOPs holds its video twice. The job
/// bakes the first copy and keeps the second, with an RPU file written in.
/// That pass holds the frames from one keyframe to the next, and the read's
/// other packets wait for them. The mux holds half as much again as that
/// pass does, which the frames of the first copy beside them would pass.
/// Each baked frame holds its source frame's RPU and HDR10+
#[test]
fn the_source_frames_read_for_a_bakes_carry_alone_wait_for_no_conversion() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mkvmerge) = testing::dev_tool("mkvmerge") else {
        return;
    };
    let Some(source) = source_of_eight_gops(dir.path()) else {
        return;
    };
    let at = |name: &str| dir.path().join(name);
    // the stream that `source.mkv` holds, twice
    let twice = at("twice.mkv");
    let (from, to) = (at("source.hevc"), twice.to_string_lossy());
    let from = from.to_string_lossy();
    testing::run_mkvmerge(&mkvmerge, &["-q", "-o", &to, &from, &from]);
    let listed = block_times(&source);
    let times = times_file(dir.path(), "baked.txt", &listed);
    let carry = Carry {
        source: twice.clone(),
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &twice, hevc(at("plain.hevc"), times))
    };
    let written_in = Conversion {
        track: Some(2),
        ..writing_rpus(&twice, &at("source.rpu.bin"))
    };
    let converted = MuxedTrack {
        conversion: Some(written_in),
        ..kept(0, 2, 0xC0)
    };
    let job = Mux {
        most_held_bytes: most_from_keyframe_to_keyframe(&twice, 2) * 3 / 2,
        ..job(
            dir.path(),
            vec![Source::Matroska(twice), Source::Baked(Box::new(bake))],
            vec![baked(1), converted],
        )
    };
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    extract_metadata(dir.path(), "out.mkv", "out");
    assert!(same(dir.path(), "out.rpu.bin", "source.rpu.bin"));
    assert!(same(dir.path(), "out.json", "source.json"));
}

/// A baked frame waits for its own source frame and no longer. The source
/// has eight GOPs, and its sound runs eight seconds past its video. The job
/// keeps the sound. The mux holds less than a quarter of that sound, so a
/// baked frame that waited longer would be let go behind later sound. The
/// baked frames go out as their source frames come: no block lies further
/// behind a block ahead of it than in the plain remux. The sound is as its
/// plain remux has it, and the RPUs are the source's
#[test]
fn a_baked_frame_waits_for_its_own_source_frame_alone() {
    let dir = tempfile::tempdir().unwrap();
    let Some(source) = source_of_eight_gops(dir.path()) else {
        return;
    };
    let at = |name: &str| dir.path().join(name);
    let input = with_a_longer_sound(dir.path(), &source, 10);
    let plain = Mux {
        output: at("plain.mkv"),
        ..job(
            dir.path(),
            vec![Source::Matroska(input.clone())],
            vec![kept(0, 1, 0xBA4E), kept(0, 2, SOUND_UID)],
        )
    };
    run(&plain).unwrap();
    let listed = block_times(&plain.output);
    let times = times_file(dir.path(), "baked.txt", &listed);
    let carry = Carry {
        source: input.clone(),
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &input, hevc(at("plain.hevc"), times))
    };
    let job = Mux {
        most_held_bytes: frame_bytes(&input, 2) / 4,
        ..job(
            dir.path(),
            vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
            vec![baked(1), kept(0, 2, SOUND_UID)],
        )
    };
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(packets(&job.output, 2), packets(&plain.output, 2));
    let back = furthest_back(&file_order(&job.output));
    let plain_back = furthest_back(&file_order(&plain.output));
    assert!(back <= plain_back, "{back:?} against {plain_back:?}");
    extract_metadata(dir.path(), "out.mkv", "out");
    extract_metadata(dir.path(), "plain.mkv", "plain");
    assert!(same(dir.path(), "out.rpu.bin", "plain.rpu.bin"));
}

/// `source` with a tone of AC-3 `secs` seconds long beside its video, as
/// ffmpeg writes them into `with-sound.mkv` in `dir`
fn with_a_longer_sound(dir: &Path, source: &Path, secs: u32) -> PathBuf {
    let text = source.to_string_lossy().into_owned();
    let tone = format!("sine=frequency=440:sample_rate=48000:duration={secs}");
    #[rustfmt::skip]
    let args = [
        "-i", &text, "-f", "lavfi", "-i", &tone, "-map", "0:v", "-map", "1:a", "-c:v", "copy",
        "-c:a", "ac3",
    ];

    ffmpeg_to_file(dir, "with-sound.mkv", &args)
}

/// A carry that writes an RPU file into the frames holds the frames of the
/// last group of pictures until the source's read ends, and the mux waits
/// for them. So no block lies further behind a block ahead of it than in
/// the plain remux, though the source's sound runs two seconds past its
/// video. The RPU file holds the source's RPUs
#[test]
fn a_carried_bake_keeps_the_order_of_its_plain_remux_beside_a_longer_sound() {
    let dir = tempfile::tempdir().unwrap();
    let Some(source) = real_source(dir.path()) else {
        return;
    };
    let at = |name: &str| dir.path().join(name);
    let input = with_a_longer_sound(dir.path(), &source, 4);
    let plain = Mux {
        output: at("plain.mkv"),
        ..job(
            dir.path(),
            vec![Source::Matroska(input.clone())],
            vec![kept(0, 1, 0xBA4E), kept(0, 2, SOUND_UID)],
        )
    };
    run(&plain).unwrap();
    let listed = block_times(&plain.output);
    let times = times_file(dir.path(), "baked.txt", &listed);
    let carry = Carry {
        source: input.clone(),
        rpu_in: Some(at("in.rpu.bin")),
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &input, hevc(at("plain.hevc"), times))
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(input), Source::Baked(Box::new(bake))],
        vec![baked(1), kept(0, 2, SOUND_UID)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(packets(&job.output, 2), packets(&plain.output, 2));
    let back = furthest_back(&file_order(&job.output));
    let plain_back = furthest_back(&file_order(&plain.output));
    assert!(back <= plain_back, "{back:?} against {plain_back:?}");
    extract_metadata(dir.path(), "out.mkv", "out");
    extract_metadata(dir.path(), "plain.mkv", "plain");
    assert!(same(dir.path(), "out.rpu.bin", "plain.rpu.bin"));
}

/// A record of profile 10.1 at level 6, as a mapping
fn record_10_1() -> BlockAdditionMapping {
    let mut record = vec![0x01, 0x00, 0x14, 0x35, 0x10];
    record.resize(24, 0);

    BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: DVVC,
        extra_data: record,
    }
}

/// The data of the BlockAddIDExtraData of each mapping of track 1 of `file`
fn mapped_records(file: &Path) -> Vec<Vec<u8>> {
    let entry = entry_of(file, 1);
    let mappings = children(entry.data()).unwrap();
    let mappings = mappings
        .iter()
        .filter(|f| f.header.id == id::BLOCK_ADDITION_MAPPING);

    mappings
        .filter_map(|mapping| {
            let fields = children(mapping.data).unwrap();
            let extra = fields
                .iter()
                .find(|f| f.header.id == id::BLOCK_ADD_ID_EXTRA_DATA);
            extra.map(|extra| extra.data.to_vec())
        })
        .collect()
}

/// A bake into AV1 with its times file takes its source frames' RPUs and
/// HDR10+ messages under a record of 10.1. Each frame lies at its source
/// frame's time, and its picture is the IVF file's
#[test]
fn a_baked_av1_stream_carries_each_source_frames_metadata_at_10_1() {
    let dir = tempfile::tempdir().unwrap();
    let Some(source) = real_source(dir.path()) else {
        return;
    };
    let ivf = plain_av1_ivf(&testing::ffmpeg(), dir.path());
    let listed = block_times(&source);
    let times = times_file(dir.path(), "baked.txt", &listed);
    let stream = BakedStream::Av1(IvfFile {
        path: ivf.clone(),
        frame_rate: Some((24000, 1001)),
        mappings: Vec::new(),
        times: Some(times),
    });
    let carry = Carry {
        codec: VideoCodec::Av1,
        mappings: vec![record_10_1()],
        ..carry_of(&dir)
    };
    let bake = Baking {
        carry: Some(carry),
        ..baking(0, 1, &source, stream)
    };
    let job = job(
        dir.path(),
        vec![Source::Matroska(source), Source::Baked(Box::new(bake))],
        vec![baked(1)],
    );
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(mapped_records(&job.output), [record_10_1().extra_data]);
    extract_metadata(dir.path(), "out.mkv", "out");
    assert!(same(dir.path(), "out.rpu.bin", "source.rpu.bin"));
    assert!(same(dir.path(), "out.json", "source.json"));
    let listed_millis: Vec<u64> = listed.iter().map(|nanos| nanos / 1_000_000).collect();
    assert_eq!(times_of(&job.output, 1), listed_millis);
    assert_eq!(pictures(&job.output), pictures(&ivf));
}

/// The video of `source.mkv` in `dir` in MP4 beside a tone of AAC, in two
/// shapes: the sound delayed by an empty edit of 500 movie ticks, so that
/// the video starts first, and the video delayed so
fn sound_and_video(dir: &Path) -> Vec<(&'static str, PathBuf)> {
    let source = dir.join("source.mkv").to_string_lossy().into_owned();
    let copy = [&["-i", &source, "-c", "copy"][..], &COPIED].concat();
    let video = ffmpeg_to_file(dir, "video.mp4", &copy);
    let primed = beside_primed_aac(dir, "primed.mp4", &video, 48_000, 2, &COPIED);
    let bytes = fs::read(&primed).unwrap();
    let movie = Movie::read(&mut Cursor::new(&bytes)).unwrap();
    // the video's trak comes first
    let delayed = |place: usize, name: &str| {
        let EditList::Media(edit) = movie.tracks[place].edits else {
            panic!("one media edit: {:?}", movie.tracks[place].edits)
        };
        let duration = u32::try_from(edit.segment_duration).unwrap();
        let media_time = i32::try_from(edit.media_time).unwrap();
        let path = dir.join(name);
        let edits = [(500, -1), (duration, media_time)];
        fs::write(&path, with_track_edits(&bytes, place, &edits)).unwrap();
        path
    };

    vec![
        ("the sound delayed", delayed(1, "sound-delayed.mp4")),
        ("the video delayed", delayed(0, "video-delayed.mp4")),
    ]
}

/// How far the furthest block of `order`, a file's blocks in its order,
/// lies before a block ahead of it
fn furthest_back(order: &[(u64, Duration)]) -> Duration {
    let mut latest = Duration::ZERO;
    let mut back = Duration::ZERO;
    for (_, time) in order {
        back = back.max(latest.saturating_sub(*time));
        latest = latest.max(*time);
    }

    back
}

/// The sound of an MP4 file lies where its plain remux puts it beside a
/// bake of the file's video, whether the mux reads that video for a carry
/// or not: the video counts in the move of the file's tracks. The baked
/// frames lie at the plain remux's times of the video. No block lies
/// further behind a block ahead of it than in the plain remux. With the
/// carry the frames hold the plain remux's RPUs and HDR10+
#[test]
fn an_mp4_sound_lies_where_its_plain_remux_puts_it_beside_a_bake_of_the_video() {
    let dir = tempfile::tempdir().unwrap();
    if real_source(dir.path()).is_none() {
        return;
    }

    let at = |name: &str| dir.path().join(name);

    for (n, (shape, file)) in sound_and_video(dir.path()).into_iter().enumerate() {
        let plain = Mux {
            output: at(&format!("plain-{n}.mkv")),
            ..job(
                dir.path(),
                vec![Source::Mp4(file.clone())],
                vec![kept(0, 1, 0xBA4E), kept(0, 2, SOUND_UID)],
            )
        };
        run(&plain).unwrap_or_else(|error| panic!("{shape}: {error}"));
        let listed = block_times(&plain.output);
        let times = times_file(dir.path(), &format!("times-{n}.txt"), &listed);
        extract_metadata(dir.path(), &format!("plain-{n}.mkv"), &format!("plain-{n}"));

        for carried in [false, true] {
            let case = format!("{shape}, carried: {carried}");
            let name = format!("baked-{n}-{carried}");
            let bake = Baking {
                carry: carried.then(|| fed_carry(&dir, &file, 1)),
                ..baking(0, 1, &file, hevc(at("plain.hevc"), times.clone()))
            };
            let job = Mux {
                output: at(&format!("{name}.mkv")),
                ..job(
                    dir.path(),
                    vec![Source::Mp4(file.clone()), Source::Baked(Box::new(bake))],
                    vec![baked(1), kept(0, 2, SOUND_UID)],
                )
            };
            run(&job).unwrap_or_else(|error| panic!("{case}: {error}"));

            assert_eq!(packets(&job.output, 2), packets(&plain.output, 2), "{case}");
            assert_eq!(block_times(&job.output), listed, "{case}");
            // the stream's frames are the video's, in its order. The blocks
            // of two tracks at one time may go in either order
            let back = furthest_back(&file_order(&job.output));
            let plain_back = furthest_back(&file_order(&plain.output));
            assert!(
                back <= plain_back,
                "{case}: {back:?} against {plain_back:?}"
            );
            if carried {
                extract_metadata(dir.path(), &format!("{name}.mkv"), &name);
                let (rpus, json) = (format!("{name}.rpu.bin"), format!("{name}.json"));
                let plain_rpus = format!("plain-{n}.rpu.bin");
                assert!(same(dir.path(), &rpus, &plain_rpus), "{case}");
                let plain_json = format!("plain-{n}.json");
                assert!(same(dir.path(), &json, &plain_json), "{case}");
            }
        }
    }
}
