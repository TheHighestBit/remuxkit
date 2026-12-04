//! Bare MPEG-1 and MPEG-2 video streams that ffmpeg cuts into frames and
//! the muxer writes: each frame's time, duration, bytes and keyframe flag,
//! and the entry, held against the fields of the streams' own headers
//! (ISO/IEC 13818-2 and 11172-2) and mkvmerge's measured output

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::{TrackEntry, id};

use super::piped_picture_tests::fixture_in;
use super::piped_tests::piped_job;
use super::tests::{output, run, video_field};
use super::{Mux, PipedClock, Source};
use crate::testing::{
    MPEG_25, MPEG_50, MPEG_B_PICTURE, MPEG_BOTTOM_FIELD, MPEG_I_PICTURE, MPEG_P_PICTURE,
    MPEG_SEQUENCE_END, MPEG_TOP_FIELD, Mpeg2Picture, mpeg_group_of_pictures, mpeg1_picture,
    mpeg1_sequence_header, mpeg2_picture, mpeg2_sequence_header,
};

/// The nanoseconds of a second
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// The start code values of a picture, a sequence header, an extension and
/// a group of pictures (ISO/IEC 13818-2, table 6-1)
const PICTURE_START: u8 = 0x00;
const SEQUENCE_HEADER: u8 = 0xB3;
const EXTENSION_START: u8 = 0xB5;
const GROUP_START: u8 = 0xB8;

/// The extension_start_code_identifier of a picture coding extension
const PICTURE_CODING_EXTENSION: u8 = 8;

/// The picture_coding_type of an I picture
const I_PICTURE: u8 = 1;

/// A block of the output
#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    time: Duration,
    /// The duration its BlockGroup states
    stated: Option<Duration>,
    keyframe: bool,
    bytes: Vec<u8>,
}

/// A frame of a stream of frame pictures, as the test reads its headers
#[derive(Debug, Clone, Copy)]
struct Frame<'a> {
    bytes: &'a [u8],
    /// Its place in the order frames are shown in
    shown: u64,
    intra: bool,
    repeats_a_field: bool,
}

/// The job that muxes the bare stream at `path` as the plan has it:
/// ffmpeg reads it with `+genpts`, and the read times its frames by their
/// headers
fn bare_job(path: PathBuf) -> Mux {
    let mut job = piped_job(path, 0, &[0]);
    let Source::Remuxed(remuxing) = &mut job.sources[0] else {
        panic!("{:?}", job.sources[0]);
    };
    remuxing.input_options = ["-fflags", "+genpts"].map(str::to_owned).to_vec();
    remuxing.clock = PipedClock::Own;
    remuxing.bare_mpeg_video = true;

    job
}

/// The job of `bare_job` over `stream`, written to a file in `dir`
fn job_of_stream(dir: &Path, stream: &[u8]) -> Mux {
    let path = dir.join("in.m2v");
    std::fs::write(&path, stream).unwrap();

    bare_job(path)
}

/// The entry and the blocks of the output of `job`
fn written(job: &Mux) -> (TrackEntry, Vec<Block>) {
    let mut file = output(job);
    let entry = file.tracks()[0].clone();
    let mut blocks = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        blocks.push(Block {
            time: packet.time,
            stated: packet.keep_duration.then_some(packet.duration).flatten(),
            keyframe: packet.keyframe,
            bytes: packet.frames.iter().flatten().copied().collect(),
        });
    }

    (entry, blocks)
}

/// Where each start code of `stream` lies, with the value that names it
fn start_codes(stream: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    let at = 0..stream.len().saturating_sub(3);

    at.filter(|at| stream[*at..*at + 3] == [0, 0, 1])
        .map(|at| (at, stream[at + 3]))
}

/// The frames of `stream`, a stream of frame pictures, in the order they
/// are decoded. A frame starts at the first sequence header, group of
/// pictures or picture after a picture's data. A group counts its frames
/// in the order they are shown, from 0, as each picture's
/// temporal_reference (ISO/IEC 13818-2, 6.3.9)
fn frames_of(stream: &[u8]) -> Vec<Frame<'_>> {
    let mut starts = Vec::new();
    let mut pictures: Vec<(u64, bool, bool)> = Vec::new();
    let (mut after_a_picture, mut group_starts, mut in_group) = (true, 0, 0);
    for (at, code) in start_codes(stream) {
        let body = &stream[at + 4..];
        if matches!(code, SEQUENCE_HEADER | GROUP_START | PICTURE_START) && after_a_picture {
            starts.push(at);
        }
        match code {
            GROUP_START => (group_starts, in_group) = (group_starts + in_group, 0),
            PICTURE_START => {
                let temporal_reference = u64::from(body[0]) << 2 | u64::from(body[1] >> 6);
                let intra = (body[1] >> 3) & 0x07 == I_PICTURE;
                pictures.push((group_starts + temporal_reference, intra, false));
                in_group += 1;
            }
            EXTENSION_START if body[0] >> 4 == PICTURE_CODING_EXTENSION => {
                pictures.last_mut().unwrap().2 = (body[3] >> 1) & 1 == 1;
            }
            _ => {}
        }
        if matches!(code, SEQUENCE_HEADER | GROUP_START | PICTURE_START) {
            after_a_picture = code == PICTURE_START;
        }
    }
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);
    let spans = starts.iter().zip(ends);

    (spans.zip(pictures))
        .map(|((start, end), (shown, intra, repeats_a_field))| Frame {
            bytes: &stream[*start..end],
            shown,
            intra,
            repeats_a_field,
        })
        .collect()
}

/// `nanos` to the nearest millisecond, a half up, as the output's ticks of
/// a millisecond hold a time
fn to_the_millisecond(nanos: u64) -> Duration {
    Duration::from_millis((nanos + 500_000) / 1_000_000)
}

/// The blocks a bare stream of `frames` gives at `rate` frames a second,
/// in the order its frames are decoded. A frame lasts two fields, or three
/// where it repeats its first field, each cut to a nanosecond (ISO/IEC
/// 13818-2, 6.3.10, in an interlaced sequence). The first frame shown lies
/// at 0, and each later one where the frame shown before it ends, as
/// mkvmerge times a bare stream [measured, mkvmerge v100]. A block states
/// its duration where it is not a frame
fn blocks_of(frames: &[Frame<'_>], (count, seconds): (u64, u64)) -> Vec<Block> {
    let lasts = |frame: &Frame| {
        let fields = 2 + u64::from(frame.repeats_a_field);
        fields * NANOS_PER_SECOND * seconds / (2 * count)
    };
    let mut in_show_order: Vec<&Frame> = frames.iter().collect();
    in_show_order.sort_by_key(|frame| frame.shown);
    let starts = |frame: &Frame| {
        let before = in_show_order
            .iter()
            .take_while(|shown| shown.shown < frame.shown);
        before.map(|shown| lasts(shown)).sum::<u64>()
    };

    (frames.iter())
        .map(|frame| Block {
            time: to_the_millisecond(starts(frame)),
            stated: (frame.repeats_a_field).then(|| to_the_millisecond(lasts(frame))),
            keyframe: frame.intra,
            bytes: frame.bytes.to_vec(),
        })
        .collect()
}

/// The fixtures are a stream of 25 frames of 25 Hz with B pictures in open
/// groups of pictures, and one of 13 frames flagged for 3:2 pulldown at
/// 30000/1001 Hz. Each frame goes out as one block of its bytes, at the
/// time its place and its fields give, as an I frame where it is one. The
/// last I frame of the pulldown stream lies at 500.5 ms by its fields, and
/// goes out at 500 ms, as mkvmerge writes it. ffmpeg's stream has it 517 ms
/// after its first frame, a field late [measured, ffmpeg n8.1]. The entry's
/// DefaultDuration is a frame
/// of the rate cut to the nanosecond, and its CodecPrivate the sequence
/// header and its extension, as mkvmerge writes them
#[test]
fn the_frames_of_a_bare_mpeg2_stream_go_out_at_the_times_their_order_and_fields_give() {
    for (name, rate) in [("open-gop.m2v", (25, 1)), ("pulldown.m2v", (30_000, 1001))] {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture_in(dir.path(), name);
        let stream = std::fs::read(&path).unwrap();
        let job = bare_job(path);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{name}");

        let (entry, blocks) = written(&job);
        let frames = frames_of(&stream);
        assert_eq!(blocks, blocks_of(&frames, rate), "{name}");
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG2"[..]));
        let frame = NANOS_PER_SECOND * rate.1 / rate.0;
        assert_eq!(entry.default_duration(), Some(Duration::from_nanos(frame)));
        let group = start_codes(&stream).find(|(_, code)| *code == GROUP_START);
        assert_eq!(entry.codec_private(), Some(&stream[..group.unwrap().0]));
    }
}

/// The fixture is 25 frames of MPEG-1 at 25 Hz with B pictures. Its
/// frames go out as an MPEG-2 stream's do, and its entry is of MPEG-1
#[test]
fn an_mpeg1_stream_goes_out_as_an_mpeg2_stream_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_in(dir.path(), "mpeg1.m1v");
    let stream = std::fs::read(&path).unwrap();
    let job = bare_job(path);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (entry, blocks) = written(&job);
    assert_eq!(blocks, blocks_of(&frames_of(&stream), (25, 1)));
    assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG1"[..]));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let group = start_codes(&stream).find(|(_, code)| *code == GROUP_START);
    assert_eq!(entry.codec_private(), Some(&stream[..group.unwrap().0]));
}

/// A frame of an interlaced sequence at 25 Hz in two field pictures:
/// `first` of `coding` and the other field, of `reference`
fn field_pair(reference: u16, coding: (u8, u8), first: u8) -> Vec<Vec<u8>> {
    let second = MPEG_TOP_FIELD + MPEG_BOTTOM_FIELD - first;
    let field = |coding: u8, structure: u8| {
        let picture = Mpeg2Picture::field(reference, coding, structure);
        mpeg2_picture(picture.with_fields(first == MPEG_TOP_FIELD, false))
    };

    vec![field(coding.0, first), field(coding.1, second)]
}

/// The two field pictures of a frame go out as one block that lasts a
/// frame, as mkvmerge writes them, the first field of either parity. An I
/// field and a P field are an I frame. A frame is shown by the order of its
/// first field (ISO/IEC 13818-2, 6.1.1.11): I0 P3 B1 B2 at 0, 120, 40 and
/// 80 ms. ffmpeg cuts a packet at a sequence end code, also between a
/// frame's fields [measured]. The two packets go out as one block
#[test]
fn the_two_field_pictures_of_a_frame_go_out_as_one_block() {
    let head = [
        mpeg2_sequence_header(MPEG_25, false),
        mpeg_group_of_pictures(true),
    ]
    .concat();
    let mut frames = [
        field_pair(0, (MPEG_I_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
        field_pair(3, (MPEG_P_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
        field_pair(1, (MPEG_B_PICTURE, MPEG_B_PICTURE), MPEG_BOTTOM_FIELD),
        field_pair(2, (MPEG_B_PICTURE, MPEG_B_PICTURE), MPEG_TOP_FIELD),
    ];
    frames[0][0].splice(..0, head);
    frames[3][0].extend_from_slice(&MPEG_SEQUENCE_END);
    let stream: Vec<u8> = frames.iter().flatten().flatten().copied().collect();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (_, blocks) = written(&job);
    let expected: Vec<Block> = (frames.iter().zip([0, 120, 40, 80]))
        .map(|(fields, millis)| Block {
            time: Duration::from_millis(millis),
            stated: None,
            keyframe: millis == 0,
            bytes: fields.concat(),
        })
        .collect();
    assert_eq!(blocks, expected);
}

/// A stream that starts with an open group of pictures has B pictures
/// after its first I picture that are shown ahead of it. They are shown
/// first, from 0, as mkvmerge writes them [measured, mkvmerge v100]. In
/// the order they are decoded, I2 B0 B1 P5 B3 B4 lie at 80, 0, 40, 200, 120
/// and 160 ms
#[test]
fn a_bare_stream_that_starts_with_an_open_groups_b_pictures_shows_them_first() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let stream = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(false),
        frame(2, MPEG_I_PICTURE),
        frame(0, MPEG_B_PICTURE),
        frame(1, MPEG_B_PICTURE),
        frame(5, MPEG_P_PICTURE),
        frame(3, MPEG_B_PICTURE),
        frame(4, MPEG_B_PICTURE),
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (_, blocks) = written(&job);
    let times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    assert_eq!(times, [80, 0, 40, 200, 120, 160].map(Duration::from_millis));
    let keyframes: Vec<bool> = blocks.iter().map(|block| block.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false, false, false]);
}

/// A stream whose sequence header changes its rate from 25 to 50 Hz: the
/// frames of the second sequence follow where those of the first end, and
/// last 20 ms. The first frame of the second sequence states its sequence
/// header as its CodecState. mkvmerge times the frames ahead of the change
/// at the new rate, so that the second sequence starts early [measured,
/// mkvmerge v100]
#[test]
fn the_frames_after_a_change_of_rate_follow_where_the_frames_before_end() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let at_50 = mpeg2_sequence_header(MPEG_50, true);
    let stream = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
        frame(2, MPEG_P_PICTURE),
        frame(1, MPEG_B_PICTURE),
        at_50.clone(),
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
        frame(1, MPEG_P_PICTURE),
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let (_, blocks) = written(&job);
    let times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    assert_eq!(times, [0, 80, 40, 120, 140].map(Duration::from_millis));
    let stated: Vec<Option<Duration>> = blocks.iter().map(|block| block.stated).collect();
    let twenty = Some(Duration::from_millis(20));
    assert_eq!(stated, [None, None, None, twenty, twenty]);
    let mut file = output(&job);
    let mut states = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        states.push(packet.codec_state.map(<[u8]>::to_vec));
    }
    assert_eq!(states, [None, None, None, Some(at_50), None]);
}

/// A field picture without its pair fails the job by name. ffmpeg's
/// stream gives the lone field and the next field as one frame [measured]
#[test]
fn a_field_picture_without_its_pair_fails_the_job() {
    let mut fields = [
        field_pair(0, (MPEG_I_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
        field_pair(1, (MPEG_P_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
        field_pair(2, (MPEG_P_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
    ];
    // the second frame's second field
    fields[1].pop();
    let head = [
        mpeg2_sequence_header(MPEG_25, false),
        mpeg_group_of_pictures(true),
    ];
    let stream = [head.concat(), fields.concat().concat()].concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    let failed = run(&job).unwrap_err().to_string();
    assert!(
        failed.contains("a field picture without its pair"),
        "{failed}"
    );
}

/// A bare stream that ends with the first field of a frame goes out
/// without it, and the job warns of it once. mkvmerge leaves the field out
/// [measured, mkvmerge v100]. The frames ahead of it go out as they would
/// without it: the last at 40 ms, lasting the DefaultDuration of a frame of
/// 25 Hz
#[test]
fn a_field_that_a_bare_stream_ends_with_is_left_out_with_a_warning() {
    let frames = [
        field_pair(0, (MPEG_I_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
        field_pair(1, (MPEG_P_PICTURE, MPEG_P_PICTURE), MPEG_TOP_FIELD),
    ];
    let lone = mpeg2_picture(Mpeg2Picture::field(2, MPEG_P_PICTURE, MPEG_TOP_FIELD));
    let head = [
        mpeg2_sequence_header(MPEG_25, false),
        mpeg_group_of_pictures(true),
    ];
    let stream = [head.concat(), frames.concat().concat(), lone].concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    let warning = "track 0: the stream ends with one field of a frame, which is left out";
    assert_eq!(run(&job).unwrap(), [warning]);

    let (entry, blocks) = written(&job);
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let expected = [
        Block {
            time: Duration::ZERO,
            stated: None,
            keyframe: true,
            bytes: [head.concat(), frames[0].concat()].concat(),
        },
        Block {
            time: Duration::from_millis(40),
            stated: None,
            keyframe: false,
            bytes: frames[1].concat(),
        },
    ];
    assert_eq!(blocks, expected);
}

/// A bare stream cut inside the headers of its last picture ends with a
/// picture header that no coding extension follows. It goes out without
/// that picture, and the job warns of it once. mkvmerge leaves the picture
/// out [measured, mkvmerge v100]. The frames ahead of it go out as they
/// would without it: I0 at 0 and P1 to P9 each 40 ms after the one before.
/// The same cut ahead of the stream's last picture fails the job by name.
/// ffmpeg reads a stream as MPEG video where it has a slice for nine of
/// each ten pictures (`mpegvideo_probe`), so each stream holds ten whole
/// frames
#[test]
fn a_bare_stream_cut_inside_its_last_pictures_headers_goes_out_without_that_picture() {
    let frame = |reference: u16| match reference {
        0 => [
            mpeg2_sequence_header(MPEG_25, true),
            mpeg_group_of_pictures(true),
            mpeg2_picture(Mpeg2Picture::frame(0, MPEG_I_PICTURE)),
        ]
        .concat(),
        _ => mpeg2_picture(Mpeg2Picture::frame(reference, MPEG_P_PICTURE)),
    };
    // the start code, and the two bytes of temporal_reference and
    // picture_coding_type
    let cut = |reference: u16| frame(reference)[..6].to_vec();
    let frames: Vec<Vec<u8>> = (0..10).map(frame).collect();
    let stream = [frames.concat(), cut(10)].concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    assert_eq!(run(&job).unwrap().len(), 1);

    let (_, blocks) = written(&job);
    let expected: Vec<Block> = (frames.iter().zip(0..))
        .map(|(bytes, n)| Block {
            time: Duration::from_millis(40 * n),
            stated: None,
            keyframe: n == 0,
            bytes: bytes.clone(),
        })
        .collect();
    assert_eq!(blocks, expected);

    let midway = [
        frames[..5].concat(),
        cut(5),
        (6..11).flat_map(frame).collect(),
    ]
    .concat();
    let job = job_of_stream(dir.path(), &midway);
    let failed = run(&job).unwrap_err().to_string();
    assert!(failed.contains("without its coding extension"), "{failed}");
}

/// The pel_aspect_ratio of a sequence header of MPEG-1 states a pixel's
/// height over its width (ISO/IEC 11172-2, 2.4.3.2). Its table, as ffmpeg's
/// `ff_mpeg1_aspect` holds it (`libavcodec/mpeg12data.c`), has 0.9157 for
/// code 8 and 0.8437 for code 6. A picture of 64 by 48 pixels is then shown
/// 64 / 0.9157 = 69.89 and 64 / 0.8437 = 75.86 pixels wide: 70 and 76 by
/// 48, to the nearest pixel. mkvmerge reads no pel_aspect_ratio, and states
/// the picture's own size [measured, mkvmerge v100]
#[test]
fn an_mpeg1_streams_pel_aspect_ratio_gives_its_display_width() {
    for (code, width) in [(8, 70), (6, 76)] {
        let mut sequence = mpeg1_sequence_header(MPEG_25);
        // aspect_ratio_information, then frame_rate_code, after twelve bits
        // of width and twelve of height
        sequence[7] = code << 4 | MPEG_25;
        let stream = [
            sequence,
            mpeg_group_of_pictures(true),
            mpeg1_picture(0, MPEG_I_PICTURE),
            mpeg1_picture(1, MPEG_P_PICTURE),
        ]
        .concat();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.m1v");
        std::fs::write(&path, &stream).unwrap();
        let job = bare_job(path);

        assert_eq!(run(&job).unwrap(), Vec::<String>::new(), "{code}");

        let (entry, _) = written(&job);
        assert_eq!(entry.child(id::CODEC_ID), Some(&b"V_MPEG1"[..]));
        assert_eq!(
            video_field(&entry, id::DISPLAY_WIDTH),
            Some(width),
            "{code}"
        );
        assert_eq!(video_field(&entry, id::DISPLAY_HEIGHT), Some(48), "{code}");
    }
}

/// The mux holds the frames that wait behind an I or P frame for the next
/// one to the most bytes the job holds of one read. A run of eight B frames
/// behind a P frame goes out whole where the job holds that run's bytes,
/// and fails the job by name where it holds a byte less. The run has its
/// times once the P frame after it comes, and no longer counts
#[test]
fn the_frames_that_wait_behind_an_i_or_p_frame_are_held_to_the_jobs_most() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let mut frames = vec![frame(9, MPEG_P_PICTURE)];
    frames.extend((1..9).map(|reference| frame(reference, MPEG_B_PICTURE)));
    let run_bytes: usize = frames.iter().map(Vec::len).sum();
    let stream = [
        mpeg2_sequence_header(MPEG_25, true),
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
        frames.concat(),
        frame(18, MPEG_P_PICTURE),
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_of_stream(dir.path(), &stream);
    job.most_held_bytes = run_bytes as u64;

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let (_, blocks) = written(&job);
    let times: Vec<Duration> = blocks.iter().map(|block| block.time).collect();
    let expected = [0, 360, 40, 80, 120, 160, 200, 240, 280, 320, 400];
    assert_eq!(times, expected.map(Duration::from_millis));

    job.most_held_bytes -= 1;
    let failed = run(&job).unwrap_err().to_string();
    let behind = run_bytes - frames[0].len();
    let says = format!("{behind} bytes of frames wait behind the frame of packet 2 of ffmpeg's");
    assert!(failed.contains(&says), "{failed}");
}

/// ffmpeg leaves out each picture of a bare stream ahead of its first I
/// picture [measured]. The plan keeps such a stream from the muxer, and
/// the read fails by name where ffmpeg's stream does not hold every byte
/// of the file
#[test]
fn a_bare_stream_that_starts_ahead_of_its_first_i_picture_fails_the_job() {
    let frame = |reference: u16, coding: u8| mpeg2_picture(Mpeg2Picture::frame(reference, coding));
    let sequence = mpeg2_sequence_header(MPEG_25, true);
    let stream = [
        sequence.clone(),
        frame(1, MPEG_P_PICTURE),
        sequence,
        mpeg_group_of_pictures(true),
        frame(0, MPEG_I_PICTURE),
        frame(1, MPEG_P_PICTURE),
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let job = job_of_stream(dir.path(), &stream);

    let failed = run(&job).unwrap_err().to_string();
    assert!(
        failed.contains(&format!("of the source's {} bytes", stream.len())),
        "{failed}"
    );
}
