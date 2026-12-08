//! An IVF file of VP8 or VP9, written by the muxer: the entry mkvmerge
//! writes of it, each frame a block of its own bytes flagged by its frame
//! type, and each at its steps of the header's rate, as a frame of AV1 is.
//! The frames follow RFC 6386 and the VP9 bitstream specification
//! (`crate::testing::vpx`)

use std::path::Path;
use std::time::Duration;

use muxkit::{EntryEdits, id};

use super::ivf_source_tests::{entry, video_uint};
use super::tests::{output, run};
use super::{Mux, MuxError, MuxedChapters, MuxedTrack, Source, VpxCodec, VpxIvfFile};
use crate::spec::Edit;
use crate::testing::{
    VP9_8_BIT_420, Vp9Format, vp8_inter_frame, vp8_key_frame, vp9_inter_frame, vp9_key_frame,
    vp9_superframe, vpx_ivf,
};

/// 30 frames a second
const THIRTY: (u32, u32) = (30, 1);

/// One frame of 30 fps lasts 1/30 s, cut to a nanosecond
const THIRTY_FRAME_NANOS: u64 = 33_333_333;

/// The size of the pictures of the IVF files' headers
const PICTURE: (u16, u16) = (321, 241);

/// The fourcc of `codec` in an IVF file
fn fourcc(codec: VpxCodec) -> &'static [u8; 4] {
    match codec {
        VpxCodec::Vp8 => b"VP80",
        VpxCodec::Vp9 => b"VP90",
    }
}

/// The mux of `bytes`, an IVF file of `codec` written as `in.ivf` in `dir`,
/// into `out.mkv` beside it. The probe read `frame_rate` of the track
fn vpx_job(dir: &Path, codec: VpxCodec, bytes: &[u8], frame_rate: Option<(u32, u32)>) -> Mux {
    let path = dir.join("in.ivf");
    std::fs::write(&path, bytes).unwrap();

    Mux {
        sources: vec![Source::VpxIvf(VpxIvfFile {
            path: path.clone(),
            codec,
            frame_rate,
        })],
        output: path.with_file_name("out.mkv"),
        webm: false,
        tracks: vec![MuxedTrack {
            source: 0,
            number: 0,
            label: "0".to_owned(),
            uid: 500,
            named: None,
            entry: EntryEdits::default(),
            sync: None,
            alone: false,
            tap: None,
            conversion: None,
        }],
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    }
}

/// The job of `frames` at their steps of a header of `rate` and of
/// `PICTURE`, for a track of 30 fps
fn job_of(dir: &Path, codec: VpxCodec, rate: (u32, u32), frames: &[(u64, Vec<u8>)]) -> Mux {
    let bytes = vpx_ivf(fourcc(codec), PICTURE, rate, frames);

    vpx_job(dir, codec, &bytes, Some(THIRTY))
}

/// One block of the output
#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    /// In whole milliseconds
    millis: u64,
    bytes: Vec<u8>,
    keyframe: bool,
    invisible: bool,
    /// The BlockDuration in whole milliseconds, where the block has one
    duration: Option<u64>,
}

/// Each block of the output
fn blocks(job: &Mux) -> Vec<Written> {
    let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap();
    let mut file = output(job);
    let mut out = Vec::new();
    while let Some((_, packet)) = file.next_packet().unwrap() {
        out.push(Written {
            millis: millis(packet.time),
            bytes: packet.frames.iter().collect::<Vec<_>>().concat(),
            keyframe: packet.keyframe,
            invisible: packet.invisible,
            duration: packet.duration.filter(|_| packet.keep_duration).map(millis),
        });
    }

    out
}

/// The time, the key flag and the BlockDuration of each block
fn timed(job: &Mux) -> Vec<(u64, bool, Option<u64>)> {
    let blocks = blocks(job).into_iter();

    blocks
        .map(|block| (block.millis, block.keyframe, block.duration))
        .collect()
}

/// The message of the failure of `job`
fn failure(job: &Mux) -> String {
    match run(job) {
        Err(MuxError::Failed(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

/// The entry mkvmerge writes of an IVF file of VP8 or VP9 [measured:
/// mkvmerge v100]: track 1 of type video, `V_VP8` or `V_VP9`, the language
/// `und` in both forms, and the header's picture, which is the display
/// too. A VP8 track has no CodecPrivate. The DefaultDuration is one frame
/// of the probe's frame rate, as an AV1 track's is, where mkvmerge writes
/// a step of the header. The plan gives the UID
#[test]
fn the_entry_is_the_one_mkvmerge_writes() {
    let dir = tempfile::tempdir().unwrap();
    for codec in [VpxCodec::Vp8, VpxCodec::Vp9] {
        let key = match codec {
            VpxCodec::Vp8 => vp8_key_frame((64, 48)),
            VpxCodec::Vp9 => vp9_key_frame(VP9_8_BIT_420, (64, 48)),
        };
        let job = job_of(dir.path(), codec, (1000, 1), &[(0, key)]);
        run(&job).unwrap();

        let written = entry(&job);
        assert_eq!(written.uid(), Some(500));
        assert_eq!(written.number(), Some(1));
        assert_eq!(written.child(id::TRACK_TYPE), Some(&[1][..]));
        let codec_id = match codec {
            VpxCodec::Vp8 => &b"V_VP8"[..],
            VpxCodec::Vp9 => &b"V_VP9"[..],
        };
        assert_eq!(written.child(id::CODEC_ID), Some(codec_id));
        assert_eq!(written.child(id::LANGUAGE), Some(&b"und"[..]));
        assert_eq!(written.child(id::LANGUAGE_BCP47), Some(&b"und"[..]));
        let lasts = Duration::from_nanos(THIRTY_FRAME_NANOS);
        assert_eq!(written.default_duration(), Some(lasts));
        let picture = [
            id::PIXEL_WIDTH,
            id::PIXEL_HEIGHT,
            id::DISPLAY_WIDTH,
            id::DISPLAY_HEIGHT,
        ];
        let sides = picture.map(|field| video_uint(&written, field));
        assert_eq!(sides, [321, 241, 321, 241].map(Some), "{codec:?}");
    }

    let vp8 = job_of(
        dir.path(),
        VpxCodec::Vp8,
        THIRTY,
        &[(0, vp8_key_frame((64, 48)))],
    );
    run(&vp8).unwrap();
    assert_eq!(entry(&vp8).codec_private(), None);
}

/// A VP9 track's CodecPrivate holds WebM's codec features of the stream's
/// first key frame, each an ID, a length of 1 and a value: the profile
/// (1), the bit depth (3) and the chroma subsampling (4), whose code is 1
/// for 4:2:0 and 3 for 4:4:4 [measured: mkvmerge v100, on files libvpx
/// encoded]. mkvmerge writes 3 for 4:2:2 and 4:4:0 too. WebM's code of
/// 4:2:2 is 2, and WebM has none of 4:4:0, which states no subsampling
#[test]
fn the_codec_private_of_vp9_holds_the_first_key_frames_profile_depth_and_subsampling() {
    let dir = tempfile::tempdir().unwrap();
    let private_of = |format: Vp9Format| {
        let key = vp9_key_frame(format, (64, 48));
        let job = job_of(dir.path(), VpxCodec::Vp9, THIRTY, &[(0, key)]);
        run(&job).unwrap();
        entry(&job).codec_private().unwrap().to_vec()
    };
    let format = |profile, bit_depth, subsampling| Vp9Format {
        profile,
        bit_depth,
        subsampling,
        rgb: false,
    };

    assert_eq!(private_of(VP9_8_BIT_420), [1, 1, 0, 3, 1, 8, 4, 1, 1]);
    let ten = private_of(format(2, 10, (true, true)));
    assert_eq!(ten, [1, 1, 2, 3, 1, 10, 4, 1, 1]);
    let twelve = private_of(format(2, 12, (true, true)));
    assert_eq!(twelve, [1, 1, 2, 3, 1, 12, 4, 1, 1]);
    let full = private_of(format(1, 8, (false, false)));
    assert_eq!(full, [1, 1, 1, 3, 1, 8, 4, 1, 3]);
    let rgb = Vp9Format {
        rgb: true,
        ..format(1, 8, (false, false))
    };
    assert_eq!(private_of(rgb), [1, 1, 1, 3, 1, 8, 4, 1, 3]);
    let ten_full = private_of(format(3, 10, (false, false)));
    assert_eq!(ten_full, [1, 1, 3, 3, 1, 10, 4, 1, 3]);
    let half_wide = private_of(format(1, 8, (true, false)));
    assert_eq!(half_wide, [1, 1, 1, 3, 1, 8, 4, 1, 2]);
    let half_high = private_of(format(1, 8, (false, true)));
    assert_eq!(half_high, [1, 1, 1, 3, 1, 8]);
}

/// The CodecPrivate comes of the first key frame wherever it lies in the
/// file: a stream of 12 bits whose first frames are inter frames states 12
/// bits, which only its key frame states. A file without a key frame gives
/// no CodecPrivate [measured: mkvmerge v100]
#[test]
fn the_codec_private_comes_of_the_first_key_frame_wherever_it_lies() {
    let dir = tempfile::tempdir().unwrap();
    let twelve = Vp9Format {
        profile: 2,
        bit_depth: 12,
        ..VP9_8_BIT_420
    };
    let frames = [
        (0, vp9_inter_frame(2, true)),
        (1, vp9_inter_frame(2, true)),
        (2, vp9_key_frame(twelve, (64, 48))),
        (3, vp9_inter_frame(2, true)),
    ];
    let job = job_of(dir.path(), VpxCodec::Vp9, THIRTY, &frames);
    run(&job).unwrap();
    let private = entry(&job).codec_private().map(<[u8]>::to_vec);
    assert_eq!(private, Some(vec![1, 1, 2, 3, 1, 12, 4, 1, 1]));
    assert_eq!(blocks(&job).len(), 4);

    let job = job_of(dir.path(), VpxCodec::Vp9, THIRTY, &frames[..2]);
    run(&job).unwrap();
    assert_eq!(entry(&job).codec_private(), None);
}

/// A header that states a side of 0 takes the side of the first key frame
/// of the file. mkvmerge reads no track of such a file, and writes a file
/// without one [measured: mkvmerge v100]. A file whose header states no
/// size and that holds no key frame fails by name
#[test]
fn a_header_of_no_size_takes_the_size_of_the_first_key_frame() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            VpxCodec::Vp8,
            vp8_key_frame((64, 48)),
            vp8_inter_frame(true),
        ),
        (
            VpxCodec::Vp9,
            vp9_key_frame(VP9_8_BIT_420, (64, 48)),
            vp9_inter_frame(0, true),
        ),
    ];
    for (codec, key, inter) in cases {
        let frames = [(0, inter.clone()), (1, key)];
        let bytes = vpx_ivf(fourcc(codec), (0, 0), THIRTY, &frames);
        let job = vpx_job(dir.path(), codec, &bytes, Some(THIRTY));
        run(&job).unwrap();
        let written = entry(&job);
        let sides = [id::PIXEL_WIDTH, id::PIXEL_HEIGHT].map(|field| video_uint(&written, field));
        assert_eq!(sides, [64, 48].map(Some), "{codec:?}");

        let wide_alone = vpx_ivf(fourcc(codec), (320, 0), THIRTY, &frames);
        let job = vpx_job(dir.path(), codec, &wide_alone, Some(THIRTY));
        run(&job).unwrap();
        let written = entry(&job);
        let sides = [id::PIXEL_WIDTH, id::PIXEL_HEIGHT].map(|field| video_uint(&written, field));
        assert_eq!(sides, [320, 48].map(Some), "{codec:?}");

        let keyless = vpx_ivf(fourcc(codec), (0, 0), THIRTY, &[(0, inter)]);
        assert_eq!(
            failure(&vpx_job(dir.path(), codec, &keyless, Some(THIRTY))),
            "the IVF file's header states no picture size, and no key frame of the file states \
             one"
        );
    }
}

/// Each frame of the file is a block of the frame's bytes, the frames of a
/// VP9 superframe together. A block is a keyframe where its frame is a key
/// frame. A first frame that is no key frame is no keyframe, as the reader
/// flags an AV1 unit, where mkvmerge flags the first block whatever it is
/// [measured: mkvmerge v100]. No block is flagged invisible, as none of
/// mkvmerge's is
#[test]
fn each_frame_is_a_block_of_its_bytes_flagged_by_its_frame_type() {
    let dir = tempfile::tempdir().unwrap();
    let key = vp9_key_frame(VP9_8_BIT_420, (64, 48));
    let hidden_then_shown = vp9_superframe(&[vp9_inter_frame(0, false), vp9_inter_frame(0, true)]);
    let frames = [
        (0, vp9_inter_frame(0, true)),
        (1, key.clone()),
        (2, hidden_then_shown.clone()),
        (3, vp9_superframe(&[vp9_inter_frame(0, false), key.clone()])),
        (4, vp9_superframe(&[key, vp9_inter_frame(0, false)])),
    ];
    let job = job_of(dir.path(), VpxCodec::Vp9, THIRTY, &frames);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let written = blocks(&job);
    let bytes: Vec<&[u8]> = written.iter().map(|block| &block.bytes[..]).collect();
    let framed: Vec<&[u8]> = frames.iter().map(|(_, frame)| &frame[..]).collect();
    assert_eq!(bytes, framed);
    let keys: Vec<bool> = written.iter().map(|block| block.keyframe).collect();
    assert_eq!(keys, [false, true, false, false, true]);
    assert!(written.iter().all(|block| !block.invisible));

    let vp8_frames = [
        (0, vp8_inter_frame(true)),
        (1, vp8_key_frame((64, 48))),
        (2, vp8_inter_frame(false)),
        (3, vp8_inter_frame(true)),
    ];
    let job = job_of(dir.path(), VpxCodec::Vp8, (1000, 1), &vp8_frames);
    run(&job).unwrap();
    let keys: Vec<bool> = blocks(&job).iter().map(|block| block.keyframe).collect();
    assert_eq!(keys, [false, true, false, false]);
}

/// libvpx times a VP8 frame that shows no picture, an alternate reference
/// frame, one tick after the frame ahead of it. Under a header of one tick
/// a frame, that is the time of the frame after it. mkvmerge writes both
/// at that time, without a BlockDuration, and the file decodes whole
/// [measured: mkvmerge v100]. So the frame that shows no picture lies
/// there, and neither block states a duration. Two frames that each show
/// a picture at one time fail by name, as two units of AV1 do
#[test]
fn a_frame_that_shows_no_picture_lies_at_the_time_of_the_frame_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let frames = [
        (0, vp8_key_frame((64, 48))),
        (1, vp8_inter_frame(false)),
        (1, vp8_inter_frame(true)),
        (2, vp8_inter_frame(true)),
    ];
    let job = job_of(dir.path(), VpxCodec::Vp8, THIRTY, &frames);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        timed(&job),
        [
            (0, true, None),
            (33, false, None),
            (33, false, None),
            (67, false, None)
        ]
    );

    let shown_twice = [
        (0, vp8_key_frame((64, 48))),
        (1, vp8_inter_frame(true)),
        (1, vp8_inter_frame(true)),
    ];
    let message = failure(&job_of(dir.path(), VpxCodec::Vp8, THIRTY, &shown_twice));
    assert!(
        message.starts_with("frame 3 of the IVF file lies at or before"),
        "{message}"
    );
    let back = [(2, vp8_key_frame((64, 48))), (1, vp8_inter_frame(false))];
    let message = failure(&job_of(dir.path(), VpxCodec::Vp8, THIRTY, &back));
    assert!(
        message.starts_with("frame 2 of the IVF file lies at or before"),
        "{message}"
    );
}

/// A block of a frame that shows no picture states no duration, and nor
/// does the block ahead of it: under a header of milliseconds, libvpx's
/// alternate reference frame lies 1 ms after the frame ahead of it
/// [measured: libvpx under 1/1000]. Each such block lasts the
/// DefaultDuration, as every block of mkvmerge's file does [measured:
/// mkvmerge v100]. Two frames that show a picture two frames apart state
/// it, as two units of AV1 do
#[test]
fn a_frame_that_shows_no_picture_states_no_duration_nor_does_the_frame_ahead_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let frames = [
        (0, vp8_key_frame((64, 48))),
        (1, vp8_inter_frame(false)),
        (33, vp8_inter_frame(true)),
        (67, vp8_inter_frame(true)),
        (133, vp8_inter_frame(true)),
    ];
    let job = job_of(dir.path(), VpxCodec::Vp8, (1000, 1), &frames);
    run(&job).unwrap();
    assert_eq!(
        timed(&job),
        [
            (0, true, None),
            (1, false, None),
            (33, false, None),
            (67, false, Some(67)),
            (133, false, None),
        ]
    );
}

/// A frame lies at its steps of the header's rate, as a unit of AV1 does.
/// Where the header names the track's frame rate, a step lasts whole
/// nanoseconds: frame 15 at 30000/1001 lies at 500.499990 ms, so in the
/// 500th. mkvmerge reads the time of a frame of VP9 exactly, and writes
/// that frame at 501 ms [measured: mkvmerge v100]. Under a time base the
/// steps are counted exactly
#[test]
fn a_frame_lies_at_its_steps_of_the_headers_rate_as_a_unit_of_av1_does() {
    let dir = tempfile::tempdir().unwrap();
    let ntsc = (30000, 1001);
    let key = vp9_key_frame(VP9_8_BIT_420, (64, 48));
    let frames: Vec<(u64, Vec<u8>)> = (0..16).map(|step| (step, key.clone())).collect();
    let bytes = vpx_ivf(b"VP90", PICTURE, ntsc, &frames);
    let job = vpx_job(dir.path(), VpxCodec::Vp9, &bytes, Some(ntsc));
    run(&job).unwrap();
    let millis: Vec<u64> = blocks(&job).iter().map(|block| block.millis).collect();
    assert_eq!(&millis[13..], [434, 467, 500]);

    // 3003 steps of 1/90000 s are 33.366667 ms, and 45045 are 500.5 ms
    let ticks = [(0, key.clone()), (3003, key.clone()), (45045, key)];
    let job = job_of(dir.path(), VpxCodec::Vp9, (90000, 1), &ticks);
    run(&job).unwrap();
    let millis: Vec<u64> = blocks(&job).iter().map(|block| block.millis).collect();
    assert_eq!(millis, [0, 33, 501]);
}

/// A file cut inside a frame, or inside a frame's header, ends the track at
/// the frame before, with a warning, as a file of AV1 does. mkvmerge leaves
/// the frame out too [measured: mkvmerge v100]
#[test]
fn a_frame_the_files_end_cuts_ends_the_track_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let frames = [
        (0, vp9_key_frame(VP9_8_BIT_420, (64, 48))),
        (1, vp9_inter_frame(0, true)),
        (2, vp9_inter_frame(0, true)),
    ];
    let whole = vpx_ivf(b"VP90", PICTURE, THIRTY, &frames);
    let last = frames[2].1.len();
    // a frame's header is 12 bytes
    for cut in [1, last, last + 5] {
        let job = vpx_job(
            dir.path(),
            VpxCodec::Vp9,
            &whole[..whole.len() - cut],
            Some(THIRTY),
        );
        let warnings = run(&job).unwrap();
        assert_eq!(
            warnings,
            ["the source ends inside a frame. Its track ends there"],
            "{cut}"
        );
        assert_eq!(blocks(&job).len(), 2, "{cut}");
    }
}

/// What does not read as an IVF file of the codec the plan names fails by
/// name: one of the other codec, one without a whole frame, and one whose
/// header names no frame rate
#[test]
fn a_file_that_does_not_read_as_ivf_of_the_codec_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let key = [(0, vp8_key_frame((64, 48)))];
    let job_of_bytes = |bytes: &[u8], codec| vpx_job(dir.path(), codec, bytes, Some(THIRTY));

    let vp8 = vpx_ivf(b"VP80", PICTURE, THIRTY, &key);
    assert_eq!(
        failure(&job_of_bytes(&vp8, VpxCodec::Vp9)),
        "the file is not VP9 in IVF"
    );
    let empty = vpx_ivf(b"VP80", PICTURE, THIRTY, &[]);
    assert_eq!(
        failure(&job_of_bytes(&empty, VpxCodec::Vp8)),
        "the IVF file holds no whole frame"
    );
    let no_rate = vpx_ivf(b"VP80", PICTURE, (0, 1), &key);
    assert_eq!(
        failure(&job_of_bytes(&no_rate, VpxCodec::Vp8)),
        "the IVF file's header names no frame rate"
    );
}
