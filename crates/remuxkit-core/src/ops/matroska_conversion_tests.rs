//! The conversion of a Matroska input's video track, planned as a job is
//! planned and written by the mux. The input is the model. Each packet
//! keeps its time, its duration, its keyframe flag, its references and its
//! BlockMores, and a frame of a track that is not converted keeps its
//! bytes. A converted frame keeps its units but its metadata. Each entry
//! keeps its elements. The differences the plan names are each asserted by
//! name

use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use muxkit::ebml::{children, uint_child};
use muxkit::{MatroskaFile, id};

use super::graph::anchor;
use super::{Step, compile};
use crate::dovi::{Nal, OBU_METADATA, ObuBuf, TemporalUnitBuf, av1c, obus, rpu_info, shown, unit};
use crate::probe::{MediaInfo, TrackEncoding};
use crate::spec::{
    ActiveArea, DolbyVision, DvTarget, Hdr10Plus, Intents, RemuxSpec, TrackRef, TrackTransform,
    VideoIntents,
};
use crate::testing::av1::{DynamicMetadataObu, hdr10plus_obu, rpu_obu, shown_frame_metadata};
use crate::testing::{
    self, Element, audio, block, block_group, cluster, dolby_vision_7, green_mile_in_av1,
    hevc_frame, hvcc, matroska, matroska_info, plan_context, rpu_nal, simple_block, subtitle,
    track_entry, zlib,
};

const VIDEO: TrackRef = TrackRef::input(0);

// hand-made units: each header names its type, the rest is filler
const AUD: Nal = &[0x46, 0x01, 0x50];
const VPS: Nal = &[0x40, 0x01, 0x0C];
const SPS: Nal = &[0x42, 0x01, 0x01];
const PPS: Nal = &[0x44, 0x01, 0xC0];
const IDR: Nal = &[0x26, 0x01, 0xAF];
const TRAIL: Nal = &[0x02, 0x01, 0xD0];
const EL: Nal = &[0x7E, 0x01, 0xAA];

/// The NAL unit types of an RPU and of a unit of the enhancement layer
const RPU_TYPE: u8 = 62;
const EL_TYPE: u8 = 63;

/// BlockAddIDTypes of Dolby Vision's records and of the enhancement
/// layer's record: the FourCCs of their boxes in an MP4 file
const DVCC: u64 = u32::from_be_bytes(*b"dvcC") as u64;
const DVVC: u64 = u32::from_be_bytes(*b"dvvC") as u64;
const HVCE: u64 = u32::from_be_bytes(*b"hvcE") as u64;

/// The mapping element of `id_type`, with bytes no reader checks
fn mapping(id_type: u64) -> Element {
    Element::Master(
        id::BLOCK_ADDITION_MAPPING,
        vec![
            Element::uint(id::BLOCK_ADD_ID_TYPE, id_type),
            Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![1, 0, 0x0E]),
        ],
    )
}

/// A BlockAdditions element of one BlockMore of `id` that holds `data`
fn block_more(id: u64, data: &[u8]) -> Element {
    let more = vec![
        Element::uint(id::BLOCK_ADD_ID, id),
        Element::Data(id::BLOCK_ADDITIONAL, data.to_vec()),
    ];

    Element::Master(
        id::BLOCK_ADDITIONS,
        vec![Element::Master(id::BLOCK_MORE, more)],
    )
}

/// A ContentEncodings element of zlib over the frames
fn zlib_encoding() -> Element {
    let encoding = vec![
        Element::uint(id::CONTENT_ENCODING_SCOPE, 1),
        Element::Master(
            id::CONTENT_COMPRESSION,
            vec![Element::uint(id::CONTENT_COMP_ALGO, 0)],
        ),
    ];

    Element::Master(
        id::CONTENT_ENCODINGS,
        vec![Element::Master(id::CONTENT_ENCODING, encoding)],
    )
}

/// The times of the video's frames of `p7_film`, in milliseconds, in the
/// file's order
const P7_FRAME_MILLIS: [u64; 8] = [0, 120, 40, 80, 160, 280, 200, 240];

/// A film at ticks of a millisecond: an HEVC track 1 of profile 7, an AC-3
/// track 2 and a PGS track 3 under zlib, with the UIDs 101 to 103, as
/// `p7_probe` has them. The video has two groups of four frames, each shown
/// as 0, 3, 1, 2. The first frame of a group is an IDR and a keyframe. Each
/// frame holds a delimiter, a slice, the RPU of profile 7 and a unit of the
/// enhancement layer. The second frame of each group is a BlockGroup that
/// lasts 40 ms and names the group's first frame. The video's entry maps
/// a Dolby Vision record and the enhancement layer's record, and states
/// frames of 40 ms. An audio block follows each frame at its time. The
/// second audio block of each group has a BlockMore of BlockAddID 1. Each
/// group ends with a subtitle line of 100 ms
fn p7_film() -> Vec<u8> {
    let rpu = rpu_nal("transformers");
    let video = track_entry(
        1,
        101,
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
        102,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let subtitle = track_entry(
        3,
        103,
        vec![
            Element::uint(id::TRACK_TYPE, 17),
            Element::Data(id::CODEC_ID, b"S_HDMV/PGS".to_vec()),
            zlib_encoding(),
        ],
    );
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![video, audio, subtitle]),
    ];

    for group in 0..2 {
        let mut blocks = Vec::new();
        for (place, timecode) in [0i16, 120, 40, 80].into_iter().enumerate() {
            let n = group * 4 + place;
            let slice = if place == 0 { IDR } else { TRAIL };
            let frame = hevc_frame(&[AUD, slice, &rpu, EL]);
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
            blocks.push(match place {
                1 => block_group(2, timecode, sound.as_bytes(), vec![block_more(1, b"more")]),
                _ => simple_block(2, timecode, sound.as_bytes()),
            });
        }
        let line = zlib(format!("line {group}").as_bytes());
        let lasts = vec![Element::uint(id::BLOCK_DURATION, 100)];
        blocks.push(block_group(3, 130, &line, lasts));
        segment.push(cluster(group as u64 * 160, blocks));
    }

    matroska(segment)
}

/// The probe of `p7_film`
fn p7_probe() -> MediaInfo {
    let mut probe = matroska_info(vec![dolby_vision_7(0), audio(1), subtitle(2)]);
    let compressed = TrackEncoding {
        kind: 0,
        algorithm: 0,
    };
    probe.tracks[2].common_mut().unwrap().content_encodings = vec![compressed];

    probe
}

/// The times of the video's frames of `av1_film`, in milliseconds
const AV1_FRAME_MILLIS: [u64; 4] = [0, 40, 80, 120];

/// The av1C of `av1_film`, which holds the first frame's RPU and HDR10+
fn av1_film_av1c() -> Vec<u8> {
    av1c(0, &[rpu_obu("pianist"), hdr10plus_obu(100)])
}

/// The temporal unit of frame `n` of `av1_film`: its RPU, its HDR10+ and
/// a shown frame
fn av1_frame(n: u32) -> TemporalUnitBuf {
    let obus: [ObuBuf; 3] = [rpu_obu("pianist"), hdr10plus_obu(100 + n), shown()];

    unit(&obus)
}

/// A film at ticks of a millisecond: an AV1 track 1 of Dolby Vision and
/// HDR10+ and an AC-3 track 2, with the UIDs 101 and 102, as `av1_probe`
/// has them. The video has four frames of 40 ms. The first is a keyframe.
/// The last is a BlockGroup that lasts 40 ms. The video's entry maps a
/// Dolby Vision record. An audio block follows each frame at its time
fn av1_film() -> Vec<u8> {
    let video = track_entry(
        1,
        101,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_AV1".to_vec()),
            Element::Data(id::CODEC_PRIVATE, av1_film_av1c()),
            mapping(DVVC),
        ],
    );
    let audio = track_entry(
        2,
        102,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut blocks = Vec::new();
    for (n, millis) in AV1_FRAME_MILLIS.into_iter().enumerate() {
        let timecode = millis as i16;
        let frame = av1_frame(n as u32);
        blocks.push(match n {
            0 => simple_block(1, timecode, &frame),
            3 => block_group(
                1,
                timecode,
                &frame,
                vec![
                    Element::uint(id::BLOCK_DURATION, 40),
                    // -40 ticks, in two's complement
                    Element::Data(id::REFERENCE_BLOCK, vec![0xD8]),
                ],
            ),
            _ => Element::Data(id::SIMPLE_BLOCK, block(1, timecode, 0, &frame)),
        });
        blocks.push(simple_block(2, timecode, format!("audio {n}").as_bytes()));
    }

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![video, audio]),
        cluster(0, blocks),
    ])
}

/// The probe of `av1_film`: the AV1 video of the fixture `green-mile`,
/// of profile 10.1, and an audio track
fn av1_probe() -> MediaInfo {
    let video = green_mile_in_av1().tracks.remove(0);

    matroska_info(vec![video, audio(1)])
}

/// The job that keeps every track of `probe`, from `input` into `output`,
/// with its video's metadata changed by `intents`
fn converting(probe: &MediaInfo, input: &Path, output: &Path, intents: VideoIntents) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(probe, input, output);
    spec.transforms.push(TrackTransform {
        track: VIDEO,
        intents: Intents::Video(intents),
    });

    spec
}

/// Writes the output of `spec` through the one step of the mux that the
/// plan makes of it. The plan's context is `probe`'s alone
fn through_the_mux(spec: &RemuxSpec, probe: &MediaInfo) {
    let context = plan_context(probe);
    let graph = compile(spec, &context, anchor(spec)).unwrap();
    let order = graph.order().unwrap();
    let [only] = order[..] else {
        panic!("one step, got {}", order.len());
    };
    let Step::Mux(mux) = &graph[only].step else {
        panic!("the plan sends the conversion to the mux");
    };

    let (ffmpeg, cancel) = (testing::ffmpeg(), AtomicBool::new(false));
    crate::mux::mux(mux, &ffmpeg, &mut |_| {}, &cancel).unwrap();
}

/// One packet of a file, as the tests compare it
#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    track: u64,
    time: Duration,
    duration: Option<Duration>,
    keyframe: bool,
    references: Vec<i64>,
    frames: Vec<Vec<u8>>,
    additions: Vec<(u64, Vec<u8>)>,
}

/// Each packet of track `number` of the file at `path`, in the file's
/// order. The reader undoes a track's zlib
fn packets_of(path: &Path, number: u64) -> Vec<Written> {
    let mut file = MatroskaFile::open(File::open(path).unwrap()).unwrap();
    let mut out = Vec::new();
    while let Some((track, packet)) = file.next_packet().unwrap() {
        if track != number {
            continue;
        }
        out.push(Written {
            track,
            time: packet.time,
            duration: packet.duration,
            keyframe: packet.keyframe,
            references: packet.references.to_vec(),
            frames: packet.frames.iter().map(<[u8]>::to_vec).collect(),
            additions: (packet.additions.iter())
                .map(|(id, data)| (id, data.to_vec()))
                .collect(),
        });
    }

    out
}

/// The children of the entry of track `number` of the file at `path`, as
/// the file stores them, each as its ID and its bytes, in the entry's
/// order. A reader shows an entry without the ContentEncodings it undoes
fn entry_of(path: &Path, number: u64) -> Vec<(u32, Vec<u8>)> {
    let file = std::fs::read(path).unwrap();
    let top = children(&file).unwrap();
    let segment = top.iter().find(|field| field.header.id == id::SEGMENT);
    let segment = children(segment.unwrap().data).unwrap();
    let tracks = segment.iter().find(|field| field.header.id == id::TRACKS);
    let entries = children(tracks.unwrap().data).unwrap().into_iter();
    let mut numbered = entries
        .map(|entry| children(entry.data).unwrap())
        .filter(|fields| {
            let of_track = uint_child(fields, id::TRACK_NUMBER).unwrap();
            of_track == Some(number)
        });
    let fields = numbered.next().unwrap().into_iter();

    fields
        .map(|field| (field.header.id, field.bytes.to_vec()))
        .collect()
}

/// `entry` without its children of `ids`
fn without(entry: &[(u32, Vec<u8>)], ids: &[u32]) -> Vec<(u32, Vec<u8>)> {
    let kept = entry.iter().filter(|(id, _)| !ids.contains(id));

    kept.cloned().collect()
}

/// The value of the unsigned child `id` of `entry`
fn uint_of(entry: &[(u32, Vec<u8>)], id: u32) -> Option<u64> {
    let (_, bytes) = entry.iter().find(|(child, _)| *child == id)?;
    let field = children(bytes).unwrap().remove(0);

    Some(
        field
            .data
            .iter()
            .fold(0, |value, byte| value << 8 | u64::from(*byte)),
    )
}

/// The MuxingApp of the file at `path`
fn muxing_app(path: &Path) -> String {
    let file = MatroskaFile::open(File::open(path).unwrap()).unwrap();

    file.info().muxing_app.clone().unwrap()
}

/// Asserts that the muxer wrote `mux`: MuxingApp names the crate where the
/// muxer writes a file ("The layout")
fn assert_written_by_the_muxer(mux: &Path) {
    assert!(
        muxing_app(mux).starts_with("muxkit "),
        "{}",
        muxing_app(mux)
    );
}

/// `packets` without their frames
fn without_frames(packets: &[Written]) -> Vec<Written> {
    let without = |packet: &Written| Written {
        frames: Vec::new(),
        ..packet.clone()
    };

    packets.iter().map(without).collect()
}

/// The BlockAddIDType of each mapping of `entry`
fn mapping_types(entry: &[(u32, Vec<u8>)]) -> Vec<u64> {
    let mappings = entry
        .iter()
        .filter(|(id, _)| *id == id::BLOCK_ADDITION_MAPPING);
    let of = |(_, bytes): &(u32, Vec<u8>)| {
        let mapping = children(bytes).unwrap().remove(0);
        let fields = children(mapping.data).unwrap();
        uint_child(&fields, id::BLOCK_ADD_ID_TYPE)
            .unwrap()
            .unwrap_or(0)
    };

    mappings.map(of).collect()
}

/// The units of an HEVC frame, each behind a length of four bytes
fn units_of(frame: &[u8]) -> Vec<Vec<u8>> {
    let mut units = Vec::new();
    let mut rest = frame;
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
        units.push(unit.to_vec());
        rest = after;
    }

    units
}

/// A profile 7 track made 8.1 keeps each packet of its input: its time,
/// its duration, its keyframe flag, its references and its BlockMores. The
/// video's frames keep their units but the RPU, which is of profile 8 now,
/// and the units of the enhancement layer, which go. The other tracks'
/// frames keep their bytes. The entries are the input's but for what the
/// plan names:
/// - the video's mappings are the record of the converted RPUs alone;
/// - the muxer states the MaxBlockAdditionID of the blocks it writes (RFC
///   9559, 5.1.4.1.16, "Entries, UIDs and numbers"). The video gets none,
///   and the audio, whose BlockMores have BlockAddID 1, gets 1;
/// - the muxer writes a PGS track plain ("Writes PGS, DVB, VobSub and USF
///   tracks plain")
#[test]
fn a_profile_7_track_made_81_keeps_its_packets_and_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, p7_film()).unwrap();
    let mux = dir.path().join("mux.mkv");
    let to_81 = VideoIntents {
        dolby_vision: Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    };
    let probe = p7_probe();
    through_the_mux(&converting(&probe, &input, &mux, to_81), &probe);
    assert_written_by_the_muxer(&mux);

    for number in 1..=3 {
        let (ours, its) = (packets_of(&mux, number), packets_of(&input, number));
        assert_eq!(
            without_frames(&ours),
            without_frames(&its),
            "track {number}"
        );
        if number == 1 {
            continue;
        }
        assert_eq!(ours, its, "track {number}");
    }
    let video = packets_of(&mux, 1);
    for (packet, source) in video.iter().zip(packets_of(&input, 1)) {
        let units = units_of(&packet.frames[0]);
        let not_metadata = |unit: &&Vec<u8>| ![RPU_TYPE, EL_TYPE].contains(&(unit[0] >> 1));
        let kept: Vec<&Vec<u8>> = units.iter().filter(not_metadata).collect();
        let of_source = units_of(&source.frames[0]);
        assert_eq!(
            kept,
            of_source.iter().filter(not_metadata).collect::<Vec<_>>()
        );
        let rpus: Vec<&Vec<u8>> = (units.iter())
            .filter(|unit| unit[0] >> 1 == RPU_TYPE)
            .collect();
        let [rpu] = rpus[..] else {
            panic!("one RPU a frame, got {}", rpus.len());
        };
        assert_eq!(rpu_info(rpu).map(|rpu| rpu.profile), Some(8));
    }
    let millis: Vec<u64> = (video.iter())
        .map(|packet| packet.time.as_millis() as u64)
        .collect();
    assert_eq!(millis, P7_FRAME_MILLIS);
    let keyframes: Vec<bool> = video.iter().map(|packet| packet.keyframe).collect();
    assert_eq!(keyframes, [true, false, false, false].repeat(2));
    for packet in &video {
        let types: Vec<u8> = units_of(&packet.frames[0])
            .iter()
            .map(|u| u[0] >> 1)
            .collect();
        assert!(!types.contains(&EL_TYPE), "{types:?}");
    }
    let audio = packets_of(&mux, 2);
    let mores: Vec<usize> = (audio.iter().enumerate())
        .filter(|(_, packet)| !packet.additions.is_empty())
        .map(|(n, _)| n)
        .collect();
    assert_eq!(mores, [1, 5]);
    let lines: Vec<Vec<Vec<u8>>> = packets_of(&mux, 3).into_iter().map(|p| p.frames).collect();
    assert_eq!(lines, [vec![b"line 0".to_vec()], vec![b"line 1".to_vec()]]);

    let named = [
        id::BLOCK_ADDITION_MAPPING,
        id::MAX_BLOCK_ADDITION_ID,
        id::CONTENT_ENCODINGS,
    ];
    for number in 1..=3 {
        let (ours, its) = (entry_of(&mux, number), entry_of(&input, number));
        assert_eq!(
            without(&ours, &named),
            without(&its, &named),
            "entry {number}"
        );
    }
    assert_eq!(mapping_types(&entry_of(&mux, 1)), [DVVC]);
    assert_eq!(mapping_types(&entry_of(&mux, 2)), Vec::<u64>::new());
    let max_of = |number| uint_of(&entry_of(&mux, number), id::MAX_BLOCK_ADDITION_ID);
    assert_eq!((max_of(1), max_of(2)), (None, Some(1)));
    let encoded = (entry_of(&mux, 3).iter()).any(|(id, _)| *id == id::CONTENT_ENCODINGS);
    assert!(!encoded);
}

/// An AV1 track whose Dolby Vision is cropped and whose HDR10+ is dropped
/// keeps each packet of its input: its time, its duration, its keyframe
/// flag and its references. Each frame keeps its OBUs but its metadata, and
/// holds its RPU alone, with no active area left. The audio keeps its
/// packets whole. The entries are the input's but for what the plan names:
/// the video's av1C loses the RPU and the HDR10+, and its mappings are the
/// record of the converted RPUs alone. The muxer states the
/// MaxBlockAdditionID of the blocks it writes (RFC 9559, 5.1.4.1.16), and
/// writes none, since no block has a BlockMore
#[test]
fn a_cropped_av1_track_without_hdr10plus_keeps_its_packets_and_its_entry() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, av1_film()).unwrap();
    let mux = dir.path().join("mux.mkv");
    let cropped = VideoIntents {
        dolby_vision: Some(DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        }),
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    };
    let probe = av1_probe();
    through_the_mux(&converting(&probe, &input, &mux, cropped), &probe);
    assert_written_by_the_muxer(&mux);

    let (ours, its) = (packets_of(&mux, 1), packets_of(&input, 1));
    assert_eq!(without_frames(&ours), without_frames(&its));
    assert_eq!(packets_of(&mux, 2), packets_of(&input, 2));
    let not_metadata = |unit: &[u8]| -> Vec<Vec<u8>> {
        let found = obus(unit).unwrap().into_iter();
        let kept = found.filter(|obu| obu.obu_type() != OBU_METADATA);
        kept.map(|obu| obu.bytes.to_vec()).collect()
    };
    for (n, (packet, source)) in ours.iter().zip(&its).enumerate() {
        let (frame, of_source) = (&packet.frames[0], &source.frames[0]);
        assert_eq!(not_metadata(frame), not_metadata(of_source), "frame {n}");
    }
    let units: Vec<TemporalUnitBuf> = ours.iter().map(|p| p.frames[0].clone()).collect();
    for (n, metadata) in shown_frame_metadata(&units).into_iter().enumerate() {
        let [DynamicMetadataObu::Rpu(rpu)] = &metadata[..] else {
            panic!("frame {n} holds its RPU alone: {metadata:?}");
        };
        let active_area = rpu_info(rpu).and_then(|rpu| rpu.active_area);
        assert_eq!(active_area, Some([0; 4]), "frame {n}");
    }
    let millis: Vec<u64> = (ours.iter())
        .map(|packet| packet.time.as_millis() as u64)
        .collect();
    assert_eq!(millis, AV1_FRAME_MILLIS);
    for (n, packet) in ours.iter().enumerate() {
        let hdr10plus = hdr10plus_obu(100 + n as u32);
        let holds = |frame: &[u8]| (frame.windows(hdr10plus.len())).any(|at| at == hdr10plus);
        assert!(!holds(&packet.frames[0]), "frame {n} keeps its HDR10+");
    }

    let named = [
        id::CODEC_PRIVATE,
        id::BLOCK_ADDITION_MAPPING,
        id::MAX_BLOCK_ADDITION_ID,
    ];
    for number in 1..=2 {
        let (ours, its) = (entry_of(&mux, number), entry_of(&input, number));
        assert_eq!(
            without(&ours, &named),
            without(&its, &named),
            "entry {number}"
        );
    }
    assert_eq!(mapping_types(&entry_of(&mux, 1)), [DVVC]);
    let max_of = uint_of(&entry_of(&mux, 1), id::MAX_BLOCK_ADDITION_ID);
    assert_eq!(max_of, None);
    let without_metadata = av1c(0, &[]);
    let file = MatroskaFile::open(File::open(&mux).unwrap()).unwrap();
    let codec_private = file.tracks()[0].codec_private().map(<[u8]>::to_vec);
    assert_eq!(codec_private, Some(without_metadata));
}
