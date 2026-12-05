//! A converted track as a stage of the mux. The model is the same job
//! without the conversion: each packet of a converted track keeps the
//! time, the length and the flags the muxer gives it there, and holds the
//! frame the pass makes of the source's frame. The other tracks' packets
//! stay as they are, in the order they had. The entry takes the edits of
//! the conversion that the caller gives

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, uint_child};
use muxkit::testing::ebml_header;
use muxkit::{BlockAdditionMapping, FrameBuf, MappingEdits, MatroskaFile, TrackEntry, id};

use super::hevc_access_units_tests::{bare_hevc_job, sets};
use super::hevc_syntax_tests::{B_SLICE, I_SLICE, IDR_N_LP, P_SLICE, TRAIL_N, TRAIL_R, slice};
use super::tests::{annex_b, film, kept, run};
use super::{BareHevc, IvfFile, Mux, MuxError, MuxedTrack, Source};
use crate::copy::{self, Rewrite};
use crate::dovi::{Conversion, Nal, NalBuf, ObuBuf, StreamFormat, TemporalUnitBuf, shown};
use crate::extract::{SourceContainer, SourceExtraction, TrackExtraction, TrackFile, extract};
use crate::spec::{DolbyVision, DvTarget, Hdr10Plus, RpuSource, TrackSync};
use crate::testing::av1::{
    DynamicHdrAv1Source, hdr10plus_obu, matroska_av1, rpu_level1_average, rpu_obu,
    rpu_of_more_than_512_bytes,
};
use crate::testing::{
    self, AV1_PATTERN_RATE, Element, Mp4File, Mp4Sample, Mp4Track, block, block_group, cluster,
    dolby_vision_box, hevc_frame, hvcc, matroska, matroska_hevc_timed, mp4_box, reading_pass,
    rpu_file_of, rpu_nal, simple_block, track_entry, visual_entry,
};
use crate::tools::ToolProgram;

// hand-made units: each header names its type, the rest is filler
pub(super) const AUD: Nal = &[0x46, 0x01, 0x50];
pub(super) const VPS: Nal = &[0x40, 0x01, 0x0C];
pub(super) const SPS: Nal = &[0x42, 0x01, 0x01];
pub(super) const PPS: Nal = &[0x44, 0x01, 0xC0];
pub(super) const IDR: Nal = &[0x26, 0x01, 0xAF];
pub(super) const TRAIL: Nal = &[0x02, 0x01, 0xD0];
pub(super) const EL: Nal = &[0x7E, 0x01, 0xAA];

/// The NAL unit types of an RPU and of a unit of the enhancement layer
pub(super) const RPU_TYPE: u8 = 62;
const EL_TYPE: u8 = 63;

/// BlockAddIDTypes of Dolby Vision's records and of the enhancement
/// layer's record: the FourCCs of their boxes in an MP4 file
const DVCC: u64 = u32::from_be_bytes(*b"dvcC") as u64;
const DVVC: u64 = u32::from_be_bytes(*b"dvvC") as u64;
const DVWC: u64 = u32::from_be_bytes(*b"dvwC") as u64;
const HVCE: u64 = u32::from_be_bytes(*b"hvcE") as u64;

/// The BlockAddIDType of ITU-T T.35 metadata
pub(super) const T35: u64 = 4;

/// A record a conversion adds, with bytes no reader checks
fn added_record() -> BlockAdditionMapping {
    BlockAdditionMapping {
        id_value: None,
        name: Some("a record".to_owned()),
        id_type: DVVC,
        extra_data: vec![1, 0, 0x10, 0x35],
    }
}

/// The mapping element of `id_type`
fn mapping(id_type: u64) -> Element {
    Element::Master(
        id::BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(id::BLOCK_ADD_ID_TYPE, id_type),
            Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![1, 0, 0x0E]),
        ],
    )
}

/// A film of an HEVC track 1 of profile 7 and an audio track 2, at ticks
/// of a millisecond. It has two groups of four frames, each shown as 0, 3,
/// 1, 2: 0, 120, 40, 80 ms, then 160 ms on. The first frame of a group is
/// an IDR and a keyframe. Frame `n`, in the file's order, holds a
/// delimiter, a slice, the units `extra(n)` and a unit of the enhancement
/// layer. The second frame of each group is a BlockGroup that lasts 40 ms
/// and names the group's first frame. An audio block follows each frame
/// at its time. The video's entry maps a Dolby Vision record and an
/// enhancement layer's record, and states frames of 40 ms
fn p7_film(extra: &dyn Fn(usize) -> Vec<NalBuf>) -> Vec<u8> {
    p7_film_of(2, extra)
}

/// `p7_film` of `groups` groups of four frames
pub(super) fn p7_film_of(groups: usize, extra: &dyn Fn(usize) -> Vec<NalBuf>) -> Vec<u8> {
    let video = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
            Element::uint(id::DEFAULT_DURATION, 40_000_000),
            mapping(DVCC),
            mapping(HVCE),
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

    for group in 0..groups {
        let mut blocks = Vec::new();
        for (place, timecode) in [0i16, 120, 40, 80].into_iter().enumerate() {
            let n = group * 4 + place;
            let slice = if place == 0 { IDR } else { TRAIL };
            let more = extra(n);
            let mut units: Vec<Nal> = vec![AUD, slice];
            units.extend(more.iter().map(Vec::as_slice));
            units.push(EL);
            let frame = hevc_frame(&units);
            let video = match place {
                0 => simple_block(1, timecode, &frame),
                1 => block_group(
                    1,
                    timecode,
                    &frame,
                    vec![
                        Element::uint(id::BLOCK_DURATION, 40),
                        // -120 ticks, in two's complement
                        Element::Data(id::REFERENCE_BLOCK, vec![0x88]),
                    ],
                ),
                _ => Element::Data(id::SIMPLE_BLOCK, block(1, timecode, 0, &frame)),
            };
            blocks.push(video);
            let sound = format!("audio {n}");
            blocks.push(simple_block(2, timecode, sound.as_bytes()));
        }
        segment.push(cluster(group as u64 * 160, blocks));
    }

    matroska(segment)
}

/// `p7_film` with the RPU of profile 7 in each frame
fn p7_film_with_rpus() -> Vec<u8> {
    let rpu = rpu_nal("transformers");
    p7_film(&|_| vec![rpu.clone()])
}

/// One packet of an output
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Written {
    /// Its track's number in the output
    pub(super) track: u64,
    pub(super) time: Duration,
    duration: Option<Duration>,
    keyframe: bool,
    references: Vec<i64>,
    pub(super) frame: FrameBuf,
}

/// Each packet of the file at `path`, in the file's order
pub(super) fn written(path: &Path) -> Vec<Written> {
    let mut file = MatroskaFile::open(File::open(path).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((track, packet)) = file.next_packet().unwrap() {
        out.push(Written {
            track,
            time: packet.time,
            duration: packet.duration,
            keyframe: packet.keyframe,
            references: packet.references.to_vec(),
            frame: packet.frames.iter().collect::<Vec<_>>().concat(),
        });
    }

    out
}

/// The entry of track `number` of the file at `path`
pub(super) fn entry_of(path: &Path, number: u64) -> TrackEntry {
    let file = MatroskaFile::open(File::open(path).unwrap()).unwrap();
    let mut tracks = file.tracks().iter();

    tracks
        .find(|entry| entry.number() == Some(number))
        .unwrap()
        .clone()
}

/// The children of `entry`, each as its bytes, but its mappings
fn without_mappings(entry: &TrackEntry) -> Vec<Vec<u8>> {
    let fields = children(entry.data()).unwrap().into_iter();
    let others = fields.filter(|field| field.header.id != id::BLOCK_ADDITION_MAPPING);

    others.map(|field| field.bytes.to_vec()).collect()
}

/// The BlockAddIDType of each mapping of `entry`
pub(super) fn mapping_types(entry: &TrackEntry) -> Vec<u64> {
    let fields = children(entry.data()).unwrap().into_iter();
    let mappings = fields.filter(|field| field.header.id == id::BLOCK_ADDITION_MAPPING);
    let type_of = |data: &[u8]| {
        let fields = children(data).unwrap();
        uint_child(&fields, id::BLOCK_ADD_ID_TYPE).unwrap().unwrap()
    };

    mappings.map(|mapping| type_of(mapping.data)).collect()
}

/// The units of an HEVC frame, each behind a length of four bytes
pub(super) fn units_of(frame: &[u8]) -> Vec<NalBuf> {
    let mut units = Vec::new();
    let mut rest = frame;
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
        units.push(unit.to_vec());
        rest = after;
    }

    units
}

/// `frame` without its units of the types of `kinds`
fn without_units(frame: &[u8], kinds: &[u8]) -> FrameBuf {
    let units = units_of(frame);
    let kept: Vec<Nal> = (units.iter())
        .filter(|unit| !kinds.contains(&(unit[0] >> 1)))
        .map(Vec::as_slice)
        .collect();

    hevc_frame(&kept)
}

/// The conversion that removes a track's Dolby Vision: its RPUs, its
/// enhancement layer and the records of both. The track is read out of
/// `input`, stored as `format`, by `number`
pub(super) fn removing_dolby_vision(
    input: &Path,
    format: StreamFormat,
    number: Option<u64>,
) -> Conversion {
    Conversion {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        }),
        mappings: MappingEdits {
            remove: vec![DVCC, DVVC, DVWC, HVCE],
            add: Vec::new(),
            max_block_addition_id: None,
        },
        ..reading_pass(input.to_owned(), format, number)
    }
}

/// Runs `job`, with the track at the place `converted` names converted by
/// its conversion
pub(super) fn run_converting(
    job: &Mux,
    converted: &(usize, Conversion),
) -> Result<Vec<String>, MuxError> {
    let (place, conversion) = converted;
    let mut job = job.clone();
    job.tracks[*place].conversion = Some(conversion.clone());

    run(&job)
}

/// The track at `place`, converted by `conversion`
pub(super) fn converted_at(place: usize, conversion: Conversion) -> (usize, Conversion) {
    (place, conversion)
}

/// The packets of `job`'s output without a conversion, then with the track
/// at `place` converted by `conversion`
fn plain_and_converted(
    job: &Mux,
    place: usize,
    conversion: Conversion,
) -> (Vec<Written>, Vec<Written>) {
    run(job).unwrap();
    let plain = written(&job.output);
    run_converting(job, &converted_at(place, conversion)).unwrap();

    (plain, written(&job.output))
}

/// Each packet of the converted track `track` holds what `expected` makes
/// of the frame of the job without the conversion, given the place of the
/// frame among the track's. Each keeps its time, its length, its keyframe
/// flag and its references. Every other packet is that job's, in its
/// order
fn assert_converted(
    plain: &[Written],
    converted: &[Written],
    track: u64,
    expected: &dyn Fn(usize, &[u8]) -> FrameBuf,
) {
    assert_eq!(converted.len(), plain.len(), "the packets");
    let mut frames = 0;
    for (at, (plain, converted)) in plain.iter().zip(converted).enumerate() {
        let frame = match plain.track == track {
            true => {
                frames += 1;
                expected(frames - 1, &plain.frame)
            }
            false => plain.frame.clone(),
        };
        let wanted = Written {
            frame,
            ..plain.clone()
        };
        assert_eq!(*converted, wanted, "packet {at}");
    }
    assert!(frames > 0, "the track has packets");
}

/// A converted track of an extra goes through its pass. Each of its frames
/// loses its RPU and its enhancement layer, and each packet keeps its
/// time, its BlockDuration, its keyframe flag and its ReferenceBlock. The
/// packets of the input's tracks and of the extra's other track stay. The
/// track's entry loses the records the conversion removes, and keeps the
/// rest
#[test]
fn a_converted_track_of_an_extra_keeps_its_packets_times_and_flags() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = super::tests::job(dir.path(), &film(Vec::new()));
    let extra = dir.path().join("extra.mkv");
    std::fs::write(&extra, p7_film_with_rpus()).unwrap();
    job.sources.push(Source::Matroska(extra.clone()));
    let of_extra = |number, uid| MuxedTrack {
        source: 1,
        label: format!("A{}", number - 1),
        ..kept(number, uid)
    };
    job.tracks.extend([of_extra(1, 201), of_extra(2, 202)]);

    run(&job).unwrap();
    let plain_entry = entry_of(&job.output, 4);
    let conversion = removing_dolby_vision(&extra, StreamFormat::Matroska, Some(1));
    let (plain, converted) = plain_and_converted(&job, 3, conversion);

    let without_dolby_vision = |_, frame: &[u8]| without_units(frame, &[RPU_TYPE, EL_TYPE]);
    assert_converted(&plain, &converted, 4, &without_dolby_vision);
    let lasting = converted
        .iter()
        .filter(|p| p.track == 4 && p.duration.is_some());
    assert!(lasting.count() >= 2, "the BlockGroups keep their lengths");
    let entry = entry_of(&job.output, 4);
    assert_eq!(mapping_types(&plain_entry), [DVCC, HVCE]);
    assert_eq!(mapping_types(&entry), Vec::<u64>::new());
    assert_eq!(without_mappings(&entry), without_mappings(&plain_entry));
}

/// An MP4 file of five frames of profile 7, whose `ctts` shows them as 0,
/// 3, 1, 2 and 4: a delimiter, a slice of the base layer and the RPU, then
/// two units of the enhancement layer. The track's entry has a `dvcC` and
/// an `hvcE`
pub(super) fn p7_mp4(dir: &Path) -> PathBuf {
    const FRAME_TICKS: u32 = 1001;
    let rpu = rpu_nal("transformers");
    let shown = [0, 3, 1, 2, 4];
    let samples: Vec<Mp4Sample> = (shown.iter().enumerate())
        .map(|(decoded, shown)| {
            let slice: Nal = if decoded % 4 == 0 { IDR } else { TRAIL };
            let units: [Nal; 5] = [AUD, slice, &rpu, EL, EL];
            let offset = (shown + 1 - decoded as i32) * FRAME_TICKS as i32;
            Mp4Sample {
                composition_offset: offset,
                sync: decoded % 4 == 0,
                ..Mp4Sample::new(&hevc_frame(&units), FRAME_TICKS)
            }
        })
        .collect();
    let boxes = [
        mp4_box(b"hvcC", &hvcc(&[VPS, SPS, PPS])),
        dolby_vision_box(b"dvcC", 7, 6, true, 6),
        mp4_box(b"hvcE", &hvcc(&[VPS, SPS, PPS])),
    ];
    let entry = visual_entry(b"hvc1", 64, 32, &boxes);
    let track = Mp4Track::new(1, b"vide", entry, 24_000, samples);

    let path = dir.join("in.mp4");
    std::fs::write(&path, Mp4File::new(vec![track]).bytes()).unwrap();

    path
}

/// The converted track of an MP4 input keeps the times, the lengths and
/// the keyframe flags that the MP4 reader gives its packets, and its
/// frames lose their RPUs and their enhancement layer. Its entry loses the
/// Dolby Vision record and the enhancement layer's record that the reader
/// makes of the file's `dvcC` and `hvcE`
#[test]
fn a_converted_track_of_an_mp4_input_keeps_the_times_of_its_reader() {
    let dir = tempfile::tempdir().unwrap();
    let path = p7_mp4(dir.path());
    let job = Mux {
        sources: vec![Source::Mp4(path.clone())],
        tracks: vec![MuxedTrack {
            named: None,
            ..kept(1, 1001)
        }],
        ..super::tests::job(dir.path(), &film(Vec::new()))
    };

    run(&job).unwrap();
    let plain_entry = entry_of(&job.output, 1);
    let conversion = removing_dolby_vision(&path, StreamFormat::Mp4, Some(1));
    let (plain, converted) = plain_and_converted(&job, 0, conversion);

    let without_dolby_vision = |_, frame: &[u8]| without_units(frame, &[RPU_TYPE, EL_TYPE]);
    assert_converted(&plain, &converted, 1, &without_dolby_vision);
    assert_eq!(mapping_types(&plain_entry), [DVCC, HVCE]);
    let entry = entry_of(&job.output, 1);
    assert_eq!(mapping_types(&entry), Vec::<u64>::new());
    assert_eq!(without_mappings(&entry), without_mappings(&plain_entry));
}

/// A bare HEVC stream of two groups of four frames shown as 0, 3, 1, 2,
/// each picture followed by the RPU `rpu`
fn bare_p7_stream(rpu: &NalBuf) -> Vec<NalBuf> {
    let mut units = sets();
    for group in 0..2u8 {
        let pictures = [
            slice(IDR_N_LP, I_SLICE, 0, 4 * group),
            slice(TRAIL_R, P_SLICE, 3, 4 * group + 1),
            slice(TRAIL_N, B_SLICE, 1, 4 * group + 2),
            slice(TRAIL_N, B_SLICE, 2, 4 * group + 3),
        ];
        for picture in pictures {
            units.extend([picture, rpu.clone()]);
        }
    }

    units
}

/// The converted track of a bare HEVC stream keeps the times and the
/// keyframe flags the framer gives its frames, and its frames lose their
/// RPUs. Its entry loses the Dolby Vision record of the stream's profile
#[test]
fn a_converted_bare_hevc_stream_keeps_the_times_of_its_framer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.hevc");
    let stream = annex_b(&bare_p7_stream(&rpu_nal("transformers")));
    std::fs::write(&path, stream).unwrap();
    let record = BlockAdditionMapping {
        id_type: DVCC,
        ..added_record()
    };
    let mut job = bare_hevc_job(path.clone(), 1 << 30);
    job.sources = vec![Source::BareHevc(BareHevc {
        path: path.clone(),
        dolby_vision_records: BTreeMap::from([(7, record)]),
        times: None,
    })];

    run(&job).unwrap();
    let plain_entry = entry_of(&job.output, 1);
    let conversion = removing_dolby_vision(&path, StreamFormat::Raw, None);
    let (plain, converted) = plain_and_converted(&job, 0, conversion);

    let without_rpus = |_, frame: &[u8]| without_units(frame, &[RPU_TYPE]);
    assert_converted(&plain, &converted, 1, &without_rpus);
    assert_eq!(mapping_types(&plain_entry), [DVCC]);
    let entry = entry_of(&job.output, 1);
    assert_eq!(mapping_types(&entry), Vec::<u64>::new());
    assert_eq!(without_mappings(&entry), without_mappings(&plain_entry));
}

/// `bytes` without the one place where `part` lies in them
fn cut_out(bytes: &[u8], part: &[u8]) -> Vec<u8> {
    let at = bytes.windows(part.len()).position(|window| window == part);
    let at = at.expect("the bytes hold the part");
    let rest = &bytes[at + part.len()..];
    let again = rest.windows(part.len()).any(|window| window == part);
    assert!(!again, "the part lies there once");

    [&bytes[..at], rest].concat()
}

/// The converted track of an IVF file keeps the times, the lengths and the
/// keyframe flags the IVF reader gives its frames. Each frame shows one
/// picture, so its place is its picture's place in display order. Each
/// loses the HDR10+ metadata OBU of its picture. Its entry keeps its Dolby
/// Vision record, which a removal of HDR10+ leaves
#[test]
fn a_converted_ivf_file_keeps_the_times_of_its_reader() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let mut job = super::tests::job(dir.path(), &film(Vec::new()));
    job.sources = vec![Source::Ivf(IvfFile {
        path: source.ivf.clone(),
        frame_rate: Some(AV1_PATTERN_RATE),
        mappings: vec![added_record()],
        times: None,
    })];
    job.tracks = vec![MuxedTrack {
        number: 0,
        named: None,
        ..kept(1, 500)
    }];

    run(&job).unwrap();
    let plain_entry = entry_of(&job.output, 1);
    let conversion = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        mappings: MappingEdits {
            remove: vec![T35],
            ..MappingEdits::default()
        },
        ..reading_pass(source.ivf.clone(), StreamFormat::Ivf, None)
    };
    let (plain, converted) = plain_and_converted(&job, 0, conversion);

    let without_hdr10plus = |shown: usize, frame: &[u8]| {
        let obu = hdr10plus_obu(DynamicHdrAv1Source::hdr10plus_average(shown));
        cut_out(frame, &obu)
    };
    assert_converted(&plain, &converted, 1, &without_hdr10plus);
    assert_eq!(entry_of(&job.output, 1), plain_entry);
}

/// The RPUs of eight frames, each of its own L1 average
fn rpus_of_eight_frames() -> Vec<NalBuf> {
    (0..8).map(rpu_of_more_than_512_bytes).collect()
}

/// The conversion that writes the RPU file `rpus` into the frames of track
/// 1 of the Matroska file `input`, in place of its own RPUs and its
/// enhancement layer
pub(super) fn writing_rpus(input: &Path, rpus: &Path) -> Conversion {
    Conversion {
        dolby_vision: Some(DolbyVision {
            source: RpuSource::File(rpus.to_owned()),
            ..DolbyVision::default()
        }),
        rpu_in: Some(rpus.to_owned()),
        ..reading_pass(input.to_owned(), StreamFormat::Matroska, Some(1))
    }
}

/// `p7_film_with_rpus` as the input of a job that keeps both its tracks,
/// and an RPU file of `rpus_of_eight_frames`, both written into `dir`
fn film_and_rpus(dir: &Path) -> (Mux, PathBuf) {
    let mut job = super::tests::job(dir, &p7_film_with_rpus());
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    let rpus = dir.join("in.bin");
    std::fs::write(&rpus, rpu_file_of(&rpus_of_eight_frames())).unwrap();

    (job, rpus)
}

/// A pass that writes an RPU file places each frame in display order
/// before it writes the frame, so it gives a frame back once the next
/// group of pictures starts. Frame `n` of the file shows at 0, 3, 1 or 2 of
/// its group, and gets the file's RPU of that place, after its last unit.
/// The packets keep the file's order and their times: the audio packets
/// between the frames wait for them
#[test]
fn frames_shown_out_of_their_order_take_the_rpus_of_their_display_order() {
    let dir = tempfile::tempdir().unwrap();
    let (job, rpus) = film_and_rpus(dir.path());
    let conversion = writing_rpus(job.input(), &rpus);
    let (plain, converted) = plain_and_converted(&job, 0, conversion);

    let by_display = rpus_of_eight_frames();
    let shown_at = [0, 3, 1, 2];
    let with_the_files_rpu = |n: usize, frame: &[u8]| {
        let display = n / 4 * 4 + shown_at[n % 4];
        let units = units_of(&without_units(frame, &[RPU_TYPE, EL_TYPE]));
        let mut units: Vec<Nal> = units.iter().map(Vec::as_slice).collect();
        units.push(&by_display[display]);
        hevc_frame(&units)
    };
    assert_converted(&plain, &converted, 1, &with_the_files_rpu);
    let of_video = converted.iter().filter(|packet| packet.track == 1);
    let averages: Vec<u16> = of_video
        .map(|packet| rpu_level1_average(units_of(&packet.frame).last().unwrap()))
        .collect();
    let by_file: Vec<u16> = (by_display.iter())
        .map(|rpu| rpu_level1_average(rpu))
        .collect();
    let in_file_order = [0, 3, 1, 2, 4, 7, 5, 6].map(|n| by_file[n]);
    assert_eq!(averages, in_file_order);
}

/// The pass goes ahead of a sync: the converted frames lie where the sync
/// puts their packets
#[test]
fn a_converted_track_is_synced_after_its_pass() {
    let dir = tempfile::tempdir().unwrap();
    let (mut job, _) = film_and_rpus(dir.path());
    let input = job.input().to_owned();
    run(&job).unwrap();
    let plain = written(&job.output);
    job.tracks[0].sync = Some(TrackSync {
        shift_ms: 250,
        stretch: None,
    });
    let conversion = removing_dolby_vision(&input, StreamFormat::Matroska, Some(1));
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    let moved = Duration::from_millis(250);
    let video = |packets: &[Written]| -> Vec<(Duration, FrameBuf)> {
        let of_video = packets.iter().filter(|packet| packet.track == 1);
        of_video
            .map(|packet| (packet.time, packet.frame.clone()))
            .collect()
    };
    let expected: Vec<(Duration, FrameBuf)> = (video(&plain).into_iter())
        .map(|(time, frame)| (time + moved, without_units(&frame, &[RPU_TYPE, EL_TYPE])))
        .collect();
    assert_eq!(video(&written(&job.output)), expected);
}

/// A converted track's own extraction is written from the packets the
/// output gets. It holds what an extraction of the output's track holds.
/// The track's parameter sets and slices read as H.265 has them, as an
/// extraction reads them
#[test]
fn a_converted_tracks_extraction_is_the_extraction_of_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let (mut job, rpus) = film_and_rpus(dir.path());
    let units = bare_p7_stream(&rpu_nal("transformers"));
    let (parameter_sets, pictures) = units.split_at(3);
    let sets: Vec<Nal> = parameter_sets.iter().map(Vec::as_slice).collect();
    let frames: Vec<[Nal; 2]> = (pictures.chunks(2))
        .map(|picture| [&picture[0][..], &picture[1][..]])
        .collect();
    let timed: Vec<(i16, &[Nal])> = ([0, 120, 40, 80, 160, 280, 200, 240].into_iter())
        .zip(&frames)
        .map(|(timecode, frame)| (timecode, &frame[..]))
        .collect();
    std::fs::write(job.input(), matroska_hevc_timed(&sets, &timed)).unwrap();
    job.tracks = vec![kept(1, 1)];
    let tapped = dir.path().join("tapped.hevc");
    job.tracks[0].tap = Some(tapped.clone());
    let conversion = writing_rpus(job.input(), &rpus);
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    let of_output = dir.path().join("of-output.hevc");
    let extraction = SourceExtraction {
        source: job.output.clone(),
        container: SourceContainer::Matroska,
        tracks: vec![TrackExtraction {
            number: 1,
            label: "0".to_owned(),
            path: of_output.clone(),
            file: TrackFile::OfCodec,
        }],
        attachments: Vec::new(),
    };
    extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let tapped = std::fs::read(&tapped).unwrap();
    assert!(!tapped.is_empty());
    assert_eq!(tapped, std::fs::read(&of_output).unwrap());
}

/// A metadata file that does not read fails the job before it writes
/// anything
#[test]
fn an_rpu_file_that_does_not_read_fails_before_the_output_exists() {
    let dir = tempfile::tempdir().unwrap();
    let (job, rpus) = film_and_rpus(dir.path());
    std::fs::write(&rpus, b"no RPU").unwrap();
    let conversion = writing_rpus(job.input(), &rpus);

    let failed = run_converting(&job, &converted_at(0, conversion));
    assert!(matches!(failed, Err(MuxError::Failed(_))), "{failed:?}");
    assert!(!job.output.exists());
}

/// The packets that wait for the frames a pass holds count against the
/// mux's bound, frames and BlockAdditionals as the read gives them. Past
/// it the job fails, and names the converted track. A pass that writes an
/// RPU file holds a group of pictures, so the packets of a group and the
/// next keyframe wait at the most. A bound of twice a group's bytes holds
/// them, group after group: the packets that went out count no longer
#[test]
fn the_packets_that_wait_for_a_pass_count_against_the_bound() {
    const GROUPS: usize = 6;
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let (mut job, _) = film_and_rpus(dir.path());
    std::fs::write(job.input(), p7_film_of(GROUPS, &|_| vec![rpu.clone()])).unwrap();
    let rpus: Vec<NalBuf> = (0..4 * GROUPS).map(rpu_of_more_than_512_bytes).collect();
    let rpu_file = dir.path().join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
    job.tracks[0].label = "V".to_owned();
    let conversions = converted_at(0, writing_rpus(job.input(), &rpu_file));

    // a frame of the group 0 of the film, and its sound
    let frame = |slice: Nal| hevc_frame(&[AUD, slice, &rpu, EL]).len() as u64;
    let group: u64 = [IDR, TRAIL, TRAIL, TRAIL].map(frame).iter().sum::<u64>() + 4 * 7;
    job.most_held_bytes = 2 * group;
    run_converting(&job, &conversions).unwrap();
    job.most_held_bytes = group;
    match run_converting(&job, &conversions) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("track V"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// A Matroska file of `doc_type` of one HEVC track whose two blocks each
/// have BlockMores of BlockAddIDs 4 and 2. Where `mapped` is given, its
/// entry maps BlockAddID 4 to that BlockAddIDType
pub(super) fn film_with_additions(doc_type: &str, mapped: Option<u64>) -> Vec<u8> {
    let more = |id: u64, data: &[u8]| {
        let fields = vec![
            Element::uint(id::BLOCK_ADD_ID, id),
            Element::Data(id::BLOCK_ADDITIONAL, data.to_vec()),
        ];
        Element::Master(id::BLOCK_MORE, fields)
    };
    let additions = || {
        Element::Master(
            id::BLOCK_ADDITIONS,
            vec![more(4, b"hdr10+"), more(2, b"two")],
        )
    };
    let mut fields = vec![
        Element::uint(id::TRACK_TYPE, 1),
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
    ];
    if let Some(id_type) = mapped {
        let mapping = vec![
            Element::uint(id::BLOCK_ADD_ID_VALUE, 4),
            Element::uint(id::BLOCK_ADD_ID_TYPE, id_type),
        ];
        fields.push(Element::Master(id::BLOCK_ADDITION_MAPPING, mapping));
    }
    let blocks = vec![
        block_group(1, 0, &hevc_frame(&[AUD, IDR]), vec![additions()]),
        block_group(1, 40, &hevc_frame(&[AUD, TRAIL]), vec![additions()]),
    ];
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 101, fields)]),
        cluster(0, blocks),
    ];

    [
        ebml_header(doc_type, 4, 8),
        Element::Wide(id::SEGMENT, segment),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect()
}

/// A conversion that removes the mapping of a BlockAddIDType removes the
/// BlockMores of its BlockAddID with it, as the copy removes them. A WebM
/// file's entries map no BlockAddID 4, which holds ITU-T T.35 metadata
/// there. The BlockMores of other BlockAddIDs stay. So it is whether the
/// pass gives each frame back as it takes it, or holds the frames, as one
/// that writes an RPU file does
#[test]
fn the_blockmores_of_a_removed_mapping_go_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let rpus = dir.path().join("in.bin");
    std::fs::write(&rpus, rpu_file_of(&rpus_of_eight_frames()[..2])).unwrap();
    let cases = [("matroska", Some(T35)), ("webm", None)]
        .into_iter()
        .flat_map(|(doc_type, mapped)| [false, true].map(|holds| (doc_type, mapped, holds)));
    for (doc_type, mapped, holds) in cases {
        let mut job = super::tests::job(dir.path(), &film_with_additions(doc_type, mapped));
        job.tracks = vec![kept(1, 101)];
        let pass = match holds {
            true => writing_rpus(job.input(), &rpus),
            false => reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1)),
        };
        let conversion = Conversion {
            hdr10plus: Some(Hdr10Plus::Drop),
            mappings: MappingEdits {
                remove: vec![T35],
                ..MappingEdits::default()
            },
            ..pass
        };
        run_converting(&job, &converted_at(0, conversion)).unwrap();

        let mut file = MatroskaFile::open(File::open(&job.output).unwrap()).unwrap();
        let mut additions = Vec::new();
        while let Some((_, packet)) = file.next_packet().unwrap() {
            additions.extend(
                packet
                    .additions
                    .iter()
                    .map(|(id, data)| (id, data.to_vec())),
            );
        }
        assert_eq!(
            additions,
            [(2, b"two".to_vec()), (2, b"two".to_vec())],
            "{doc_type}, holding frames: {holds}"
        );
        assert_eq!(mapping_types(&entry_of(&job.output, 1)), Vec::<u64>::new());
    }
}

/// A metadata OBU of a light level of 0 and 0: its header with a size
/// field, its size, `metadata_type` 1, MaxCLL, MaxFALL and its trailing
/// bits (AV1 5.8.1, 5.8.2, 6.7.3)
fn light_level_obu() -> ObuBuf {
    vec![(5 << 3) | 0b10, 6, 1, 0, 0, 0, 0, 0x80]
}

/// A conversion of an AV1 track that changes its metadata takes the RPU
/// and the HDR10+ out of the av1C, as the copy does: the frames hold what
/// the pass writes. The av1C keeps its four bytes of fields and its other
/// config OBUs
#[test]
fn a_converted_av1_tracks_av1c_loses_its_dynamic_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let light_level = light_level_obu();
    let av1c = crate::dovi::av1c(0, &[light_level.clone(), rpu_obu("pianist")]);
    let units: Vec<TemporalUnitBuf> = (0..2).map(|_| crate::dovi::unit(&[shown()])).collect();
    let mut job = super::tests::job(dir.path(), &matroska_av1(&av1c, &units));
    job.tracks = vec![kept(1, 101)];
    let conversion = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    let written = entry_of(&job.output, 1);
    let without = crate::dovi::av1c(0, &[light_level]);
    assert_eq!(written.codec_private(), Some(&without[..]));
}

/// A converted track whose file has no block of it fails the job, as the
/// copy fails it: the pass has no frame to convert
#[test]
fn a_converted_track_without_a_block_fails() {
    let dir = tempfile::tempdir().unwrap();
    let silent = p7_film_of(0, &|_| Vec::new());
    let mut job = super::tests::job(dir.path(), &silent);
    job.tracks = vec![kept(1, 201)];
    let conversion = Conversion {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };

    let failed = run_converting(&job, &converted_at(0, conversion));
    assert!(matches!(failed, Err(MuxError::Failed(_))), "{failed:?}");
}

/// The copy of `job`'s input into `output`, with track 1 converted by
/// `conversion` under the mapping edits it states
pub(super) fn copied(
    job: &Mux,
    conversion: &Conversion,
    output: &Path,
) -> Result<Vec<String>, copy::Failure> {
    use muxkit::copy::CopyEdits;
    use muxkit::{KeptTrack, OutputTrack};

    let kept = |number, uid, rewritten| {
        OutputTrack::Kept(KeptTrack {
            number,
            uid,
            rewritten,
            mappings: match rewritten {
                true => conversion.mappings.clone(),
                false => MappingEdits::default(),
            },
            ..Default::default()
        })
    };
    let rewrite = Rewrite {
        input: job.input().to_owned(),
        output: output.to_owned(),
        conversions: vec![conversion.clone()],
        carries: Vec::new(),
        encodes: Vec::new(),
        edits: CopyEdits {
            tracks: vec![kept(1, 201, true), kept(2, 202, false)],
            ..CopyEdits::default()
        },
    };
    let no_ffmpeg = ToolProgram::External("no-such-ffmpeg".into());
    let cancel = AtomicBool::new(false);

    copy::rewrite(&rewrite, &no_ffmpeg, None, None, &mut |_| {}, &cancel)
}

/// A frame with two RPUs ahead of its next slice has the second dropped,
/// and a pass that finds no RPU of the track's own fails. The mux warns and
/// fails as the copy does
#[test]
fn the_passes_warnings_and_failures_are_the_copys() {
    let dir = tempfile::tempdir().unwrap();
    let rpu = rpu_nal("transformers");
    let twice = p7_film(&|n| match n {
        2 => vec![rpu.clone(), rpu.clone()],
        _ => vec![rpu.clone()],
    });
    let mut job = super::tests::job(dir.path(), &twice);
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    let to_81 = Conversion {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..reading_pass(job.input().to_owned(), StreamFormat::Matroska, Some(1))
    };
    let conversions = converted_at(0, to_81.clone());
    let by_the_copy = copied(&job, &to_81, &dir.path().join("copy.mkv")).unwrap();
    assert!(!by_the_copy.is_empty());
    assert_eq!(run_converting(&job, &conversions).unwrap(), by_the_copy);

    std::fs::write(job.input(), p7_film(&|_| Vec::new())).unwrap();
    let copy = copied(&job, &to_81, &dir.path().join("copy.mkv"));
    let Err(copy::Failure::Pass(crate::dovi::Failure::Stream(by_the_copy))) = copy else {
        panic!("{copy:?}");
    };
    match run_converting(&job, &conversions) {
        Err(MuxError::Failed(reason)) => assert_eq!(reason, by_the_copy),
        other => panic!("{other:?}"),
    }
}

/// The stage and the copy convert a Matroska input alike: the same frames
/// at the same times with the same flags, and an entry of the same
/// mappings. The muxer states the MaxBlockAdditionID of the blocks it
/// writes (RFC 9559, 5.1.4.1.16), which the copy takes from the conversion
#[test]
fn the_stage_converts_a_matroska_input_as_the_copy_does() {
    let dir = tempfile::tempdir().unwrap();
    let (job, rpus) = film_and_rpus(dir.path());
    let conversion = Conversion {
        mappings: MappingEdits {
            remove: vec![DVCC, HVCE],
            add: vec![added_record()],
            max_block_addition_id: Some(1),
        },
        ..writing_rpus(job.input(), &rpus)
    };
    let copy = dir.path().join("copy.mkv");
    copied(&job, &conversion, &copy).unwrap();
    run_converting(&job, &converted_at(0, conversion)).unwrap();

    assert_eq!(written(&job.output), written(&copy));
    let (ours, the_copys) = (entry_of(&job.output, 1), entry_of(&copy, 1));
    assert_eq!(mapping_types(&ours), [DVVC]);
    assert_eq!(mapping_types(&ours), mapping_types(&the_copys));
}
