//! An HEVC frame whose NAL unit lengths do not match its size, in a track
//! the mux converts. A length that runs past the frame's end does not
//! match, nor does a frame that ends inside a length. The stage writes such
//! a frame as its source has it, and every other frame as the pass makes
//! it. The pass still counts the frame, so each frame after it keeps its
//! place in decode order and in display order. Where the pass changes the
//! track's frames, the job warns of the count, one line a track. A test
//! damages the frames of a film it writes, and works out each frame and
//! each entry it expects by hand from the bytes it wrote

use std::path::{Path, PathBuf};
use std::time::Duration;

use muxkit::{FrameBuf, id};

use super::conversion_tests::{
    AUD, EL, IDR, PPS, SPS, TRAIL, VPS, converted_at, copied, run_converting, units_of,
    writing_rpus, written,
};
use super::tests::{job, kept};
use super::{Mux, MuxError, MuxedTrack, Source};
use crate::dovi::{Conversion, Nal, NalBuf, StreamFormat, rpu_info};
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus};
use crate::testing::av1::rpu_of_more_than_512_bytes;
use crate::testing::{
    Element, Mp4File, Mp4Sample, Mp4Track, cluster, hdr10plus_frame, hdr10plus_json,
    hdr10plus_json_averages, hdr10plus_sei, hevc_frame, hvcc, matroska, mp4_box, reading_pass,
    rpu_file_of, rpu_nal, simple_block, track_entry, visual_entry,
};

/// The frames of each film, in two groups of four
const FRAMES: usize = 8;

/// The time of each frame in milliseconds, in the file's order. Each group
/// is shown as 0, 3, 1, 2
const TIMES: [u64; FRAMES] = [0, 120, 40, 80, 160, 280, 200, 240];

/// The place of each frame in display order, by its place in the file
const SHOWN_AT: [usize; FRAMES] = [0, 3, 1, 2, 4, 7, 5, 6];

/// The place in the file of the frame shown at each place
const SHOWN: [usize; FRAMES] = [0, 2, 3, 1, 4, 6, 7, 5];

/// A frame in the middle of the film
const MIDDLE: usize = 5;

/// What a test does to the bytes of a frame
#[derive(Debug, Clone, Copy)]
enum Damage {
    /// The length of the frame's slice, its third unit, becomes this
    Slice(u32),
    /// The length of the frame's first unit becomes this
    FirstUnit(u32),
    /// Two bytes of a length follow the frame's last unit
    EndsInsideALength,
}

/// The damages a test tries in turn: a slice's length of 3, of 0x7FFFFFF0
/// and of 0, and a frame that ends inside a length
const EACH_DAMAGE: [Damage; 4] = [
    Damage::Slice(3),
    Damage::Slice(0x7FFF_FFF0),
    Damage::Slice(0),
    Damage::EndsInsideALength,
];

impl Damage {
    /// The frame of `units`, each behind a length of four bytes, with the
    /// damage
    fn of(self, units: &[NalBuf]) -> FrameBuf {
        let mut frame = hevc_frame(&nals_of(units));
        match self {
            Damage::Slice(length) => {
                let at = 4 + units[0].len() + 4 + units[1].len();
                frame[at..at + 4].copy_from_slice(&length.to_be_bytes());
            }
            Damage::FirstUnit(length) => frame[..4].copy_from_slice(&length.to_be_bytes()),
            Damage::EndsInsideALength => frame.extend([0, 0]),
        }

        frame
    }
}

fn nals_of(units: &[NalBuf]) -> Vec<Nal<'_>> {
    units.iter().map(Vec::as_slice).collect()
}

/// The slice of frame `n`: an IDR first in its group, a trailing picture
/// after it. Twenty bytes of 0xFF follow its header. So a length read from
/// its first bytes, or from those after its third, runs past any frame
fn slice(n: usize) -> NalBuf {
    let header = if n.is_multiple_of(4) { IDR } else { TRAIL };

    [header, &[0xFF; 20]].concat()
}

/// The units of frame `n` of a film: a delimiter, an HDR10+ SEI of
/// AverageRGB 100 + n, the slice, the RPU `rpu` and a unit of the
/// enhancement layer
fn units(n: usize, rpu: &[u8]) -> Vec<NalBuf> {
    let sei = hdr10plus_sei(100 + n as u32);

    vec![AUD.to_vec(), sei, slice(n), rpu.to_vec(), EL.to_vec()]
}

/// The frames of a film whose frame `n` holds `units(n)`, each behind a
/// length of four bytes. A frame `damaged` names has its damage
fn frames_of(units: &dyn Fn(usize) -> Vec<NalBuf>, damaged: &[(usize, Damage)]) -> Vec<FrameBuf> {
    let frame = |n: usize| match damaged.iter().find(|(at, _)| *at == n) {
        Some((_, damage)) => damage.of(&units(n)),
        None => hevc_frame(&nals_of(&units(n))),
    };

    (0..FRAMES).map(frame).collect()
}

/// The bytes of the audio block that follows frame `n`
fn sound(n: usize) -> Vec<u8> {
    format!("sound {n}").into_bytes()
}

/// The job that keeps both tracks of a Matroska film written into `dir`:
/// an HEVC track 1 of `frames` at `TIMES`, and an audio track 2 whose
/// blocks follow the frames at their times. Each group of four frames lies
/// in a cluster of its own
fn job_of(dir: &Path, frames: &[FrameBuf]) -> Mux {
    let video = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
        ],
    );
    let audio = track_entry(
        2,
        202,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![video, audio]),
    ];
    for group in 0..FRAMES / 4 {
        let start = 4 * group;
        let mut blocks = Vec::new();
        for n in start..start + 4 {
            let timecode = (TIMES[n] - TIMES[start]) as i16;
            blocks.push(simple_block(1, timecode, &frames[n]));
            blocks.push(simple_block(2, timecode, &sound(n)));
        }
        segment.push(cluster(TIMES[start], blocks));
    }

    let mut job = job(dir, &matroska(segment));
    job.tracks = vec![kept(1, 201), kept(2, 202)];

    job
}

/// A pass over the film's video that changes the frames by `intent`
fn changing(job: &Mux, intent: fn(&mut Conversion)) -> Conversion {
    let mut conversion = reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1));
    intent(&mut conversion);

    conversion
}

fn to_81(conversion: &mut Conversion) {
    conversion.dolby_vision = Some(DolbyVision {
        target: DvTarget::Profile81,
        ..DolbyVision::default()
    });
}

fn dropping_hdr10plus(conversion: &mut Conversion) {
    conversion.hdr10plus = Some(Hdr10Plus::Drop);
}

/// Asserts that the output of `job` holds a packet for each of the
/// source's, at the source's times. Each audio packet is the source's. A
/// video frame `damaged` names is its frame of `sources`. `converted`
/// asserts what every other video frame holds, by its place in the file
fn assert_written(
    job: &Mux,
    sources: &[FrameBuf],
    damaged: &[usize],
    converted: &dyn Fn(usize, &[u8]),
) {
    let packets = written(&job.output);
    assert_eq!(packets.len(), 2 * FRAMES, "the packets");
    let of_track = |track| packets.iter().filter(move |packet| packet.track == track);
    for (n, packet) in of_track(1).enumerate() {
        assert_eq!(packet.time, Duration::from_millis(TIMES[n]), "frame {n}");
        match damaged.contains(&n) {
            true => assert!(packet.frame == sources[n], "frame {n} is its source's"),
            false => converted(n, &packet.frame),
        }
    }
    for (n, packet) in of_track(2).enumerate() {
        assert_eq!(packet.time, Duration::from_millis(TIMES[n]), "sound {n}");
        assert_eq!(packet.frame, sound(n), "sound {n}");
    }
}

/// Asserts that `frame` holds `units`, the units of a frame of profile 7,
/// at profile 8.1: the units ahead of the RPU, then an RPU of profile 8,
/// without the enhancement layer
fn assert_at_81(frame: &[u8], units: &[NalBuf]) {
    let written = units_of(frame);
    assert_eq!(written.len(), 4, "the enhancement layer is gone");
    assert_eq!(written[..3], units[..3]);
    let rpu = rpu_info(&written[3]).unwrap();
    assert_eq!((rpu.profile, rpu.enhancement), (8, None));
}

/// `units` without the HDR10+ SEI, the second unit, behind their lengths
fn without_hdr10plus(mut units: Vec<NalBuf>) -> FrameBuf {
    units.remove(1);

    hevc_frame(&nals_of(&units))
}

/// A pass that gives each frame back as it takes it: a conversion to 8.1,
/// and one that drops HDR10+. A frame in the track's middle whose slice's
/// length is 3, 0x7FFFFFF0 or 0, or that ends inside a length, goes out as
/// its source has it. Every other frame goes out converted. The output
/// holds a packet for each of the source's, at its time
#[test]
fn a_damaged_frame_goes_out_as_its_source_where_the_pass_gives_frames_back_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);

    for damage in EACH_DAMAGE {
        let sources = frames_of(&own, &[(MIDDLE, damage)]);
        let job = job_of(dir.path(), &sources);

        let conversion = changing(&job, to_81);
        run_converting(&job, &converted_at(0, conversion)).unwrap();
        let at_81 = |n: usize, frame: &[u8]| assert_at_81(frame, &own(n));
        assert_written(&job, &sources, &[MIDDLE], &at_81);

        let conversion = changing(&job, dropping_hdr10plus);
        run_converting(&job, &converted_at(0, conversion)).unwrap();
        let dropped = |n: usize, frame: &[u8]| {
            assert!(frame == without_hdr10plus(own(n)), "{damage:?}: frame {n}");
        };
        assert_written(&job, &sources, &[MIDDLE], &dropped);
    }
}

/// The RPUs of an RPU file of an entry for each frame, each of its own L1
/// average
fn rpu_entries() -> Vec<NalBuf> {
    (0..FRAMES).map(rpu_of_more_than_512_bytes).collect()
}

/// The RPU file of `rpu_entries`, written into `dir`
fn rpu_file(dir: &Path) -> PathBuf {
    let path = dir.join("in.bin");
    std::fs::write(&path, rpu_file_of(&rpu_entries())).unwrap();

    path
}

/// `units` with the units from the RPU on in place of the RPU file's entry
/// `entry`, behind their lengths
fn with_rpu_entry(mut units: Vec<NalBuf>, entry: usize) -> FrameBuf {
    units.truncate(3);
    units.push(rpu_entries()[entry].clone());

    hevc_frame(&nals_of(&units))
}

/// A pass that writes an RPU file into the frames holds each until it knows
/// its place in display order. A damaged frame in the track's middle goes
/// out as its source has it, and takes the entry of its place, which no
/// other frame takes. Every other frame holds the entry of its own place in
/// place of its RPU and its enhancement layer
#[test]
fn a_damaged_frame_goes_out_as_its_source_where_the_pass_holds_frames() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);
    let rpus = rpu_file(dir.path());

    for damage in EACH_DAMAGE {
        let sources = frames_of(&own, &[(MIDDLE, damage)]);
        let job = job_of(dir.path(), &sources);
        let conversion = writing_rpus(job.input(), &rpus);
        run_converting(&job, &converted_at(0, conversion)).unwrap();

        let with_entry = |n: usize, frame: &[u8]| {
            let expected = with_rpu_entry(own(n), SHOWN_AT[n]);
            assert!(frame == expected, "{damage:?}: frame {n}");
        };
        assert_written(&job, &sources, &[MIDDLE], &with_entry);
    }
}

/// The AverageRGB of each entry of the HDR10+ JSON a test writes into the
/// frames
fn json_average(entry: usize) -> u32 {
    500 + entry as u32
}

/// The pass that writes the RPU file and an HDR10+ JSON into the frames,
/// each of an entry for each frame. The files are written into `dir`
fn writing_both_files(job: &Mux, dir: &Path) -> Conversion {
    let json = dir.join("in.json");
    let frames: Vec<String> = (0..FRAMES)
        .map(|n| hdr10plus_frame(json_average(n)))
        .collect();
    std::fs::write(&json, hdr10plus_json(&frames)).unwrap();

    Conversion {
        hdr10plus_in: Some(json),
        ..writing_rpus(job.input(), &rpu_file(dir))
    }
}

/// The frame of `units` with the entries of place `entry` of the files of
/// `writing_both_files`. The HDR10+ SEI goes ahead of the slice, and the
/// RPU after it. The track's own SEI, RPU and enhancement layer go
fn with_both_entries(units: &[NalBuf], entry: usize) -> FrameBuf {
    let sei = hdr10plus_sei(json_average(entry));
    let rpu = &rpu_entries()[entry];

    hevc_frame(&[AUD, &sei, &units[2], rpu])
}

/// A damaged frame that is the track's first, one that is its last, and two
/// in a row go out as their sources have them. So it is on a pass that
/// gives each frame back as it takes it, and on one that holds them. The
/// first frame's first length runs past it, so no unit of it can be read.
/// It has no slice to put the HDR10+ metadata of its place before, and
/// needs none. Every other frame holds what its pass makes of it
#[test]
fn damaged_frames_at_the_tracks_ends_and_in_a_row_go_out_as_their_sources() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);
    let cases: [&[(usize, Damage)]; 3] = [
        &[(0, Damage::FirstUnit(0x7FFF_FFF0))],
        &[(FRAMES - 1, Damage::EndsInsideALength)],
        &[(2, Damage::Slice(3)), (3, Damage::Slice(0))],
    ];

    for damaged in cases {
        let sources = frames_of(&own, damaged);
        let job = job_of(dir.path(), &sources);
        let places: Vec<usize> = damaged.iter().map(|(n, _)| *n).collect();

        let conversion = changing(&job, dropping_hdr10plus);
        run_converting(&job, &converted_at(0, conversion)).unwrap();
        let dropped = |n: usize, frame: &[u8]| {
            assert!(frame == without_hdr10plus(own(n)), "{damaged:?}: frame {n}");
        };
        assert_written(&job, &sources, &places, &dropped);

        let conversion = writing_both_files(&job, dir.path());
        run_converting(&job, &converted_at(0, conversion)).unwrap();
        let with_entries = |n: usize, frame: &[u8]| {
            let expected = with_both_entries(&own(n), SHOWN_AT[n]);
            assert!(frame == expected, "{damaged:?}: frame {n}");
        };
        assert_written(&job, &sources, &places, &with_entries);
    }
}

/// The pass over the film's video that writes the files `rpu_out` and
/// `hdr10plus_out` out of the frames, and changes nothing
fn reading_out(job: &Mux, rpu_out: Option<PathBuf>, hdr10plus_out: Option<PathBuf>) -> Conversion {
    Conversion {
        rpu_out,
        hdr10plus_out,
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    }
}

/// The warning of one frame of track 0 written as its source has it
const ONE_FRAME: &str = "track 0: 1 frame whose NAL unit lengths do not match its size is \
                         written as the source has it, without the conversion";

/// A pass that writes an RPU file and an HDR10+ JSON out of the frames, of
/// a track whose frames each hold an RPU of their own. A damaged frame
/// whose units that can be read hold its metadata gives the files that
/// metadata. One whose slice's length runs past it keeps its HDR10+ SEI,
/// which lies ahead of the slice. The pass changes no frame, so every
/// frame goes out as its source has it, and the job warns of no damaged
/// frame. An undamaged frame without an RPU repeats the RPU of the frame
/// before it in the file, and the job warns of that
#[test]
fn a_damaged_frame_gives_the_files_written_out_the_metadata_of_its_units_that_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let own_rpu = |n: usize| match n {
        2 => None,
        n => Some(rpu_of_more_than_512_bytes(n)),
    };
    let own = |n: usize| {
        let mut units = units(n, &[]);
        match own_rpu(n) {
            Some(rpu) => units[3] = rpu,
            None => drop(units.remove(3)),
        }
        units
    };
    let (rpus, json) = (dir.path().join("out.bin"), dir.path().join("out.json"));

    let sources = frames_of(&own, &[(MIDDLE, Damage::EndsInsideALength)]);
    let job = job_of(dir.path(), &sources);
    let conversion = reading_out(&job, Some(rpus.clone()), Some(json.clone()));
    let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();

    let repeated = |n: usize| own_rpu(n).or_else(|| own_rpu(n - 1)).unwrap();
    let in_display_order: Vec<NalBuf> = SHOWN.iter().map(|&n| repeated(n)).collect();
    assert!(std::fs::read(&rpus).unwrap() == rpu_file_of(&in_display_order));
    let averages: Vec<u32> = SHOWN.iter().map(|&n| 100 + n as u32).collect();
    assert_eq!(hdr10plus_json_averages(&json), averages);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("without an RPU"), "{warnings:?}");
    assert_written(&job, &sources, &(0..FRAMES).collect::<Vec<_>>(), &|_, _| ());

    let sources = frames_of(&own, &[(MIDDLE, Damage::Slice(0x7FFF_FFF0))]);
    let job = job_of(dir.path(), &sources);
    let conversion = reading_out(&job, None, Some(json.clone()));
    let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
    assert_eq!(hdr10plus_json_averages(&json), averages);
    assert_eq!(warnings, Vec::<String>::new());
}

/// A damaged frame whose units that can be read lack the metadata of a file
/// written out of the frames fails the job. The failure names the track
/// and the frame, and no file is written. The units ahead of a slice whose
/// length runs past the frame hold its HDR10+ SEI, and not its RPU. A frame
/// whose first length runs past it holds neither
#[test]
fn a_damaged_frame_without_the_metadata_of_a_file_written_out_fails_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let own = |n: usize| units(n, &rpu_of_more_than_512_bytes(n));
    let (rpus, json) = (dir.path().join("out.bin"), dir.path().join("out.json"));
    let cases = [
        (Damage::Slice(0x7FFF_FFF0), Some(rpus.clone()), None),
        (Damage::FirstUnit(0x7FFF_FFF0), None, Some(json.clone())),
        (
            Damage::FirstUnit(0x7FFF_FFF0),
            Some(rpus.clone()),
            Some(json.clone()),
        ),
    ];

    for (damage, rpu_out, hdr10plus_out) in cases {
        let sources = frames_of(&own, &[(MIDDLE, damage)]);
        let job = job_of(dir.path(), &sources);
        let conversion = reading_out(&job, rpu_out, hdr10plus_out);
        match run_converting(&job, &converted_at(0, conversion)) {
            Err(MuxError::Failed(reason)) => {
                assert!(reason.contains("track 0"), "{reason}");
                assert!(reason.contains("frame 5 in stream order"), "{reason}");
            }
            other => panic!("{damage:?}: {other:?}"),
        }
        assert!(!rpus.exists() && !json.exists(), "{damage:?}: no file");
    }
}

/// The job warns of the frames of a track that go out as their sources
/// have them, in one line for the track. A clean track warns of nothing,
/// though a frame of it holds a unit of length 0. That frame is converted
#[test]
fn the_job_warns_of_a_tracks_damaged_frames_in_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);
    let three = "track 0: 3 frames whose NAL unit lengths do not match their sizes are \
                 written as the source has them, without the conversion";
    let cases: [(&[usize], &str); 2] = [(&[MIDDLE], ONE_FRAME), (&[1, 2, 6], three)];

    for (at, warned) in cases {
        let damaged: Vec<(usize, Damage)> = at.iter().map(|&n| (n, Damage::Slice(0))).collect();
        let job = job_of(dir.path(), &frames_of(&own, &damaged));
        let conversion = changing(&job, dropping_hdr10plus);
        let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
        assert_eq!(warnings, [warned]);
    }

    let with_an_empty_unit = |n: usize| {
        let mut units = own(n);
        if n == 3 {
            units.insert(1, Vec::new());
        }
        units
    };
    let sources = frames_of(&with_an_empty_unit, &[]);
    let job = job_of(dir.path(), &sources);
    let conversion = changing(&job, dropping_hdr10plus);
    let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    let dropped = |n: usize, frame: &[u8]| {
        assert!(frame == without_hdr10plus(own(n)), "frame {n}");
    };
    assert_written(&job, &sources, &[], &dropped);
}

/// An MP4 file's HEVC track goes through the same pass. A damaged sample
/// in its middle goes out as its source has it, and every other sample
/// loses its HDR10+ SEI. The job warns of the sample
#[test]
fn a_damaged_sample_of_an_mp4_track_goes_out_as_its_source() {
    const FRAME_TICKS: u32 = 1001;
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);
    let sources = frames_of(&own, &[(MIDDLE, Damage::Slice(3))]);
    let samples: Vec<Mp4Sample> = (sources.iter().enumerate())
        .map(|(n, frame)| Mp4Sample {
            composition_offset: (SHOWN_AT[n] as i32 + 1 - n as i32) * FRAME_TICKS as i32,
            sync: n.is_multiple_of(4),
            ..Mp4Sample::new(frame, FRAME_TICKS)
        })
        .collect();
    let boxes = [mp4_box(b"hvcC", &hvcc(&[VPS, SPS, PPS]))];
    let entry = visual_entry(b"hvc1", 64, 32, &boxes);
    let track = Mp4Track::new(1, b"vide", entry, 24_000, samples);
    let path = dir.path().join("in.mp4");
    std::fs::write(&path, Mp4File::new(vec![track]).bytes()).unwrap();
    let job = Mux {
        sources: vec![Source::Mp4(path.clone())],
        tracks: vec![MuxedTrack {
            named: None,
            ..kept(1, 1001)
        }],
        ..job(dir.path(), &[])
    };

    let conversion = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..reading_pass(path, StreamFormat::Mp4, Some(1))
    };
    let warnings = run_converting(&job, &converted_at(0, conversion)).unwrap();
    assert_eq!(warnings, [ONE_FRAME]);
    let frames: Vec<FrameBuf> = (written(&job.output).into_iter())
        .map(|packet| packet.frame)
        .collect();
    assert_eq!(frames.len(), FRAMES);
    for (n, frame) in frames.iter().enumerate() {
        let expected = match n {
            MIDDLE => sources[n].clone(),
            n => without_hdr10plus(own(n)),
        };
        assert!(*frame == expected, "sample {n}");
    }
}

/// The Matroska copy keeps its own way with a damaged frame, which this
/// rule leaves. It writes the frame with the units of it that can be read,
/// as its pass makes them, and warns of nothing. The units ahead of a slice
/// whose length runs past the frame are a delimiter and an HDR10+ SEI, and
/// a pass that drops HDR10+ keeps the delimiter
#[test]
fn the_copy_writes_a_damaged_frame_with_its_units_that_can_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let own = |n: usize| units(n, &rpu);
    let sources = frames_of(&own, &[(MIDDLE, Damage::Slice(0x7FFF_FFF0))]);
    let job = job_of(dir.path(), &sources);
    let copy = dir.path().join("copy.mkv");

    let conversion = changing(&job, dropping_hdr10plus);
    let warnings = copied(&job, &conversion, &copy).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
    let video = written(&copy)
        .into_iter()
        .filter(|packet| packet.track == 1);
    let frames: Vec<FrameBuf> = video.map(|packet| packet.frame).collect();
    assert_eq!(frames.len(), FRAMES);
    assert_eq!(frames[MIDDLE], hevc_frame(&[AUD]));
}
