//! A track whose RPUs and HDR10+ metadata the mux reads out of its frames,
//! as it writes the track as its file has it: a pass without an intent
//! that writes an RPU file, an HDR10+ JSON, or both. The model of the
//! output is the same job without the pass, byte for byte but for its dates
//! and its SegmentUUID. The model of each file is the one the pass writes
//! in a read of the track's file of its own. The entries a test expects of
//! the files are worked out by hand from the frames' order

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use muxkit::ebml::{Child, children};
use muxkit::{BlockAdditionMapping, id};

use super::conversion_tests::{AUD, IDR, PPS, SPS, TRAIL, VPS, converted_at, run_converting};
use super::hevc_access_units_tests::{bare_hevc_job, sets};
use super::hevc_syntax_tests::{
    B_SLICE, CRA_NUT, I_SLICE, P_SLICE, RASL_N, TRAIL_N, TRAIL_R, slice,
};
use super::tests::{annex_b, job, kept, run};
use super::{BareHevc, Mux, Source};
use crate::dovi::{self, Conversion, Nal, NalBuf, RPU_NAL_HEADER, StreamFormat, TemporalUnitBuf};
use crate::testing::av1::{
    DynamicHdrAv1Source, av1_units, matroska_av1, matroska_av1_codec_private, rpu_level1_average,
    rpu_of_more_than_512_bytes,
};
use crate::testing::{
    self, Element, block_group, cluster, hdr10plus_json_averages, hdr10plus_sei, hevc_frame, hvcc,
    matroska, nals, reading_pass, simple_block, track_entry,
};

/// A unit of filler data (H.265 7.3.2.8)
const FILLER: Nal = &[0x4C, 0x01, 0xFF, 0xFF, 0x80];

/// An end of sequence unit (H.265 7.3.2.6)
const END_OF_SEQUENCE: Nal = &[0x48, 0x01];

/// A padding OBU without a size field, which only a unit's last OBU may be
/// (AV1 5.3.1)
const PADDING_WITHOUT_SIZE: &[u8] = &[15 << 3, 0xAA, 0xBB];

/// The metadata files a pass reads out of the frames
#[derive(Debug, Clone, Copy)]
enum Asked {
    Rpus,
    Hdr10Plus,
    Both,
}

const EACH: [Asked; 3] = [Asked::Rpus, Asked::Hdr10Plus, Asked::Both];

impl Asked {
    fn rpus(self) -> bool {
        matches!(self, Asked::Rpus | Asked::Both)
    }

    fn hdr10plus(self) -> bool {
        matches!(self, Asked::Hdr10Plus | Asked::Both)
    }
}

/// The pass without an intent over track `number` of `input`, stored as
/// `format`. It writes the files `asked` names into `dir`, as `read.bin` and
/// `read.json`
fn reading_out(
    input: &Path,
    format: StreamFormat,
    number: Option<u64>,
    dir: &Path,
    asked: Asked,
) -> Conversion {
    Conversion {
        rpu_out: asked.rpus().then(|| dir.join("read.bin")),
        hdr10plus_out: asked.hdr10plus().then(|| dir.join("read.json")),
        ..reading_pass(input.to_owned(), format, number)
    }
}

/// The bytes of the Matroska file at `path` with its DateUTC, its
/// SegmentUUID and the date of each track's statistics zeroed
fn undated(path: &Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    let mut out = bytes.clone();
    let mut zero = |data: &[u8]| {
        let at = data.as_ptr() as usize - bytes.as_ptr() as usize;
        out[at..at + data.len()].fill(0);
    };
    let is_date = |field: &Child| {
        field.header.id == id::TAG_NAME && field.data == b"_STATISTICS_WRITING_DATE_UTC"
    };

    let file = children(&bytes).unwrap();
    for segment in file.iter().filter(|e| e.header.id == id::SEGMENT) {
        for element in children(segment.data).unwrap() {
            let fields = children(element.data).unwrap_or_default();
            match element.header.id {
                id::INFO => {
                    let dated = |f: &&Child| matches!(f.header.id, id::DATE_UTC | id::SEGMENT_UUID);
                    fields.iter().filter(dated).for_each(|f| zero(f.data));
                }
                id::TAGS => {
                    let tags = fields.iter().flat_map(|tag| children(tag.data).unwrap());
                    for simple in tags.filter(|f| f.header.id == id::SIMPLE_TAG) {
                        let fields = children(simple.data).unwrap();
                        if fields.iter().any(is_date) {
                            let value = fields.iter().filter(|f| f.header.id == id::TAG_STRING);
                            value.for_each(|f| zero(f.data));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    out
}

/// `conversion` writing its files beside its own, each name led by
/// `alone-`
fn writing_beside(conversion: &Conversion) -> Conversion {
    let beside = |path: &Option<PathBuf>| {
        let path = path.as_ref()?;
        let name = path.file_name()?.to_string_lossy();
        Some(path.with_file_name(format!("alone-{name}")))
    };

    Conversion {
        rpu_out: beside(&conversion.rpu_out),
        hdr10plus_out: beside(&conversion.hdr10plus_out),
        ..conversion.clone()
    }
}

/// Runs `job` without a pass, then with the track at `place` read out by
/// `conversion`. Asserts that both outputs hold the same bytes, but for
/// their dates and their SegmentUUID. Then runs the pass of `conversion` in
/// a read of the track's file of its own, and asserts that it writes the
/// same files
fn assert_read_out_as_alone(job: &Mux, place: usize, conversion: &Conversion) {
    run(job).unwrap();
    let plain = undated(&job.output);
    run_converting(job, &converted_at(place, conversion.clone())).unwrap();
    assert!(
        undated(&job.output) == plain,
        "{:?}: the output is the job's without the pass",
        conversion.format
    );

    let alone = writing_beside(conversion);
    dovi::convert(&alone, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    let files = [
        (&conversion.rpu_out, &alone.rpu_out),
        (&conversion.hdr10plus_out, &alone.hdr10plus_out),
    ];
    for (read_out, alone) in files {
        let (Some(read_out), Some(alone)) = (read_out, alone) else {
            continue;
        };
        let read_out_bytes = std::fs::read(read_out).unwrap();
        assert!(
            read_out_bytes == std::fs::read(alone).unwrap(),
            "{:?}: {} is the read of its own's",
            conversion.format,
            read_out.display()
        );
    }
}

/// The L1 average of each RPU of the RPU file at `path`, in its order
fn rpu_file_averages(path: &Path) -> Vec<u16> {
    let file = std::fs::read(path).unwrap();
    let rpus = nals(&file).into_iter();

    rpus.map(|rpu| rpu_level1_average(&[&RPU_NAL_HEADER[..], rpu].concat()))
        .collect()
}

/// Asserts that the files of `conversion` hold the RPUs whose L1 averages
/// are `rpus`, and the HDR10+ metadata whose AverageRGBs are `hdr10plus`,
/// each in display order
fn assert_entries(conversion: &Conversion, rpus: &[u16], hdr10plus: &[u32]) {
    if let Some(path) = &conversion.rpu_out {
        assert_eq!(rpu_file_averages(path), rpus);
    }
    if let Some(path) = &conversion.hdr10plus_out {
        assert_eq!(hdr10plus_json_averages(path), hdr10plus);
    }
}

/// The place in display order of frame `n` in the file's order, of groups
/// of four frames each shown as 0, 3, 1, 2
fn shown_at(n: usize) -> usize {
    n / 4 * 4 + [0, 3, 1, 2][n % 4]
}

/// The AverageRGB of the HDR10+ metadata of the frame shown at `place`
fn average_shown_at(place: usize) -> u32 {
    100 + place as u32
}

/// The L1 average of the RPU of the frame shown at `place`
fn level1_shown_at(place: usize) -> u16 {
    1000 + place as u16
}

/// What a test writes into each frame of a stream beside its own units
#[derive(Debug, Clone, Copy)]
struct Entries {
    /// The frame in the file's order that ends the stream's sequence
    last: usize,
    /// Whether frame 3 gets an empty unit, which a bare stream cannot hold
    empty: bool,
}

impl Entries {
    /// `units`, the units of frame `n` in the file's order, with the HDR10+
    /// metadata of the frame shown at `place` ahead of the first slice, and
    /// the RPU of that frame after the last unit. Frame 1 gets a second RPU
    /// and frame 2 filler data. The last frame gets the end of its sequence
    fn written_into(self, n: usize, mut units: Vec<NalBuf>, place: usize) -> Vec<NalBuf> {
        let slice = units.iter().position(|unit| unit[0] >> 1 < 32);
        let slice = slice.unwrap_or(units.len());
        units.insert(slice, hdr10plus_sei(average_shown_at(place)));
        units.push(rpu_of_more_than_512_bytes(place));
        match n {
            1 => units.push(rpu_of_more_than_512_bytes(99)),
            2 => units.push(FILLER.to_vec()),
            3 if self.empty => units.push(Vec::new()),
            _ => {}
        }
        if n == self.last {
            units.push(END_OF_SEQUENCE.to_vec());
        }

        units
    }
}

/// The frames of two groups of four, each behind lengths of four bytes:
/// a delimiter and a slice, with `Entries` written into them
fn hevc_frames() -> Vec<Vec<u8>> {
    let entries = Entries {
        last: 7,
        empty: true,
    };
    let frame = |n: usize| {
        let slice = if n.is_multiple_of(4) { IDR } else { TRAIL };
        let units = entries.written_into(n, vec![AUD.to_vec(), slice.to_vec()], shown_at(n));
        hevc_frame(&units.iter().map(Vec::as_slice).collect::<Vec<Nal>>())
    };

    (0..8).map(frame).collect()
}

/// The mapping element of `id_type`, which maps no BlockAddID
fn mapping(id_type: &[u8; 4]) -> Element {
    let fields = vec![
        Element::uint(id::BLOCK_ADD_ID_TYPE, u32::from_be_bytes(*id_type).into()),
        Element::Data(id::BLOCK_ADD_ID_EXTRA_DATA, vec![1, 0, 0x0E]),
    ];

    Element::Master(id::BLOCK_ADDITION_MAPPING, fields)
}

/// A film of an HEVC track 1 and an audio track 2, at ticks of a
/// millisecond, of `hevc_frames` shown at 0, 120, 40 and 80 ms, then 160 ms
/// on. The first frame of a group is a keyframe. The second is a
/// BlockGroup that lasts 40 ms, names the group's first frame, and has a
/// BlockMore of BlockAddID 2. An audio block follows each frame. The
/// video's entry maps a Dolby Vision record and an enhancement layer's
/// record
fn hevc_film() -> Vec<u8> {
    let video = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
            Element::uint(id::DEFAULT_DURATION, 40_000_000),
            mapping(b"dvcC"),
            mapping(b"hvcE"),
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
    let more = Element::Master(
        id::BLOCK_MORE,
        vec![
            Element::uint(id::BLOCK_ADD_ID, 2),
            Element::Data(id::BLOCK_ADDITIONAL, b"two".to_vec()),
        ],
    );
    let frames = hevc_frames();
    let mut segment = vec![
        Element::Master(
            id::INFO,
            vec![
                Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
                Element::Data(id::MUXING_APP, b"test".to_vec()),
                Element::Data(id::WRITING_APP, b"test".to_vec()),
            ],
        ),
        Element::Master(id::TRACKS, vec![video, audio]),
    ];
    for group in 0..2 {
        let mut blocks = Vec::new();
        for (place, timecode) in [0i16, 120, 40, 80].into_iter().enumerate() {
            let frame = &frames[group * 4 + place];
            blocks.push(match place {
                0 => simple_block(1, timecode, frame),
                1 => block_group(
                    1,
                    timecode,
                    frame,
                    vec![
                        Element::uint(id::BLOCK_DURATION, 40),
                        // -120 ticks, in two's complement
                        Element::Data(id::REFERENCE_BLOCK, vec![0x88]),
                        Element::Master(id::BLOCK_ADDITIONS, vec![more.clone()]),
                    ],
                ),
                _ => Element::Data(id::SIMPLE_BLOCK, testing::block(1, timecode, 0, frame)),
            });
            blocks.push(simple_block(
                2,
                timecode,
                format!("audio {place}").as_bytes(),
            ));
        }
        segment.push(cluster(group as u64 * 160, blocks));
    }

    matroska(segment)
}

/// The L1 averages and the AverageRGBs of eight frames in display order
fn eight_frames_entries() -> (Vec<u16>, Vec<u32>) {
    let places = 0..8;

    (
        places.clone().map(level1_shown_at).collect(),
        places.map(average_shown_at).collect(),
    )
}

/// The mux reads the RPUs, the HDR10+ metadata, or both out of a Matroska
/// file's HEVC track, and writes the output of the same job without the
/// pass: each block as the file holds it, a second RPU, filler data, an
/// empty unit and the end of a sequence among them, with its BlockMore,
/// under the entry the file gives. Each file holds each frame's entry in
/// display order, as the read of its own writes it
#[test]
fn the_mux_reads_the_metadata_out_of_a_matroska_files_hevc_track() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &hevc_film());
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    let (rpus, hdr10plus) = eight_frames_entries();

    for asked in EACH {
        let format = StreamFormat::Matroska;
        let conversion = reading_out(job.input(), format, Some(1), dir.path(), asked);
        assert_read_out_as_alone(&job, 0, &conversion);
        assert_entries(&conversion, &rpus, &hdr10plus);
    }
}

/// The job that keeps the bare HEVC stream at `path`, whose RPUs are of
/// profile 8, with a record of that profile
fn bare_stream_job(path: &Path) -> Mux {
    let record = BlockAdditionMapping {
        id_value: None,
        name: Some("a record".to_owned()),
        id_type: u32::from_be_bytes(*b"dvvC").into(),
        extra_data: vec![1, 0, 0x10, 0x35],
    };
    let mut job = bare_hevc_job(path.to_owned(), 1 << 30);
    job.sources = vec![Source::BareHevc(BareHevc {
        path: path.to_owned(),
        dolby_vision_records: BTreeMap::from([(8, record)]),
        times: None,
    })];

    job
}

/// How many frames `x265_frames` holds
const X265_FRAMES: usize = 48;

/// The frames that libx265 writes of `hevc_source`, as a bare stream into
/// `dir`, in groups of eight without B pictures. Each frame is shown in the
/// order it is decoded, and is led by a delimiter. `Entries` are written
/// into each frame, of its own place. A bare stream holds no empty unit
fn x265_frames(dir: &Path) -> Vec<Vec<NalBuf>> {
    let path = dir.join("x265.hevc");
    let options = "aud=1:bframes=0:keyint=8:min-keyint=8:log-level=error";
    let output = ["-x265-params", options, "-f", "hevc"];
    testing::hevc_source(&testing::ffmpeg(), &[], &output, &path);
    let stream = std::fs::read(&path).unwrap();
    let mut frames: Vec<Vec<NalBuf>> = Vec::new();
    for nal in nals(&stream) {
        if nal[0] >> 1 == AUD[0] >> 1 || frames.is_empty() {
            frames.push(Vec::new());
        }
        frames.last_mut().unwrap().push(nal.to_vec());
    }
    assert_eq!(frames.len(), X265_FRAMES);
    let entries = Entries {
        last: X265_FRAMES - 1,
        empty: false,
    };

    (frames.into_iter().enumerate())
        .map(|(n, frame)| entries.written_into(n, frame, n))
        .collect()
}

/// The L1 averages and the AverageRGBs of the frames of `x265_frames`, in
/// display order
fn x265_entries() -> (Vec<u16>, Vec<u32>) {
    let places = 0..X265_FRAMES;

    (
        places.clone().map(level1_shown_at).collect(),
        places.map(average_shown_at).collect(),
    )
}

/// The mux reads the RPUs, the HDR10+ metadata, or both out of a bare HEVC
/// stream, and writes the output of the same job without the pass, under
/// the Dolby Vision record the plan gives the stream: the frames the framer
/// makes of each access unit, a second RPU, filler data and the end of a
/// sequence among them. Each file holds each frame's entry in display
/// order, as the read of its own writes it
#[test]
fn the_mux_reads_the_metadata_out_of_a_bare_hevc_stream() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.hevc");
    std::fs::write(&path, annex_b(&x265_frames(dir.path()).concat())).unwrap();
    let job = bare_stream_job(&path);
    let (rpus, hdr10plus) = x265_entries();

    for asked in EACH {
        let conversion = reading_out(&path, StreamFormat::Raw, None, dir.path(), asked);
        assert_read_out_as_alone(&job, 0, &conversion);
        assert_entries(&conversion, &rpus, &hdr10plus);
    }
}

/// `units` with a temporal delimiter ahead of the first and a padding OBU
/// without a size field after the last OBU of the second
fn with_a_delimiter_and_a_padding(mut units: Vec<TemporalUnitBuf>) -> Vec<TemporalUnitBuf> {
    units[0] = [&dovi::delimiter()[..], &units[0]].concat();
    units[1].extend_from_slice(PADDING_WITHOUT_SIZE);

    units
}

/// The L1 averages and the AverageRGBs of the frames of the AV1 source, in
/// display order
fn av1_entries() -> (Vec<u16>, Vec<u32>) {
    let frames = 0..crate::testing::av1::DYNAMIC_HDR_AV1_FRAMES;

    (
        frames
            .clone()
            .map(DynamicHdrAv1Source::level1_average)
            .collect(),
        frames.map(DynamicHdrAv1Source::hdr10plus_average).collect(),
    )
}

/// The mux reads the RPUs, the HDR10+ metadata, or both out of a Matroska
/// file's AV1 track, and writes the output of the same job without the
/// pass: each block as the file holds it, a temporal delimiter and an OBU
/// without a size field among them. Each file holds each frame's entry, as
/// the read of its own writes it
#[test]
fn the_mux_reads_the_metadata_out_of_a_matroska_files_av1_track() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let units = with_a_delimiter_and_a_padding(av1_units(&source.matroska));
    let av1c = matroska_av1_codec_private(&source.matroska);
    let mut job = job(dir.path(), &matroska_av1(&av1c, &units));
    job.tracks = vec![kept(1, 101)];
    let (rpus, hdr10plus) = av1_entries();

    for asked in EACH {
        let format = StreamFormat::Matroska;
        let conversion = reading_out(job.input(), format, Some(1), dir.path(), asked);
        assert_read_out_as_alone(&job, 0, &conversion);
        assert_entries(&conversion, &rpus, &hdr10plus);
    }
}

/// A bare stream that starts at a CRA picture, whose three RASL pictures
/// the framer leaves out, then two pictures it keeps, then a second CRA
/// and a picture after it. Each picture carries the entries of its place
/// among the eight in display order, by the order of their counts 5 to 12
fn starting_at_a_cra() -> Vec<(NalBuf, usize)> {
    vec![
        (slice(CRA_NUT, I_SLICE, 8, 0), 3),
        (slice(RASL_N, B_SLICE, 6, 1), 1),
        (slice(RASL_N, B_SLICE, 5, 2), 0),
        (slice(RASL_N, B_SLICE, 7, 3), 2),
        (slice(TRAIL_R, P_SLICE, 10, 4), 5),
        (slice(TRAIL_N, B_SLICE, 9, 5), 4),
        (slice(CRA_NUT, I_SLICE, 11, 6), 6),
        (slice(TRAIL_R, P_SLICE, 12, 7), 7),
    ]
}

/// The bare HEVC stream of `pictures`, each a slice and the place in
/// display order whose entries `Entries` write into it, behind a delimiter.
/// The parameter sets follow the first delimiter
fn bare_stream(pictures: &[(NalBuf, usize)]) -> Vec<u8> {
    let entries = Entries {
        last: pictures.len() - 1,
        empty: false,
    };
    let mut units = Vec::new();
    for (n, (slice, place)) in pictures.iter().enumerate() {
        let mut own = vec![AUD.to_vec(), slice.clone()];
        if n == 0 {
            own.splice(1..1, sets());
        }
        units.extend(entries.written_into(n, own, *place));
    }

    annex_b(&units)
}

/// The files the mux reads out of a bare stream hold what the output
/// carries. The framer leaves out the RASL pictures of a first CRA, so the
/// files hold the entries of the five frames it keeps, in display order
#[test]
fn the_files_read_out_of_a_bare_stream_hold_the_frames_the_output_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.hevc");
    std::fs::write(&path, bare_stream(&starting_at_a_cra())).unwrap();
    let job = bare_stream_job(&path);
    let conversion = reading_out(&path, StreamFormat::Raw, None, dir.path(), Asked::Both);
    run_converting(&job, &converted_at(0, conversion.clone())).unwrap();

    let kept = [3, 4, 5, 6, 7];
    let (rpus, hdr10plus) = (kept.map(level1_shown_at), kept.map(average_shown_at));
    assert_entries(&conversion, &rpus, &hdr10plus);
}

/// A Matroska file cut inside the sound block behind its last frame, and a
/// bare stream cut inside its last frame's slice, which leaves that frame
/// out. The mux that reads the metadata out goes on past each, and warns of
/// what the same job without the pass warns of. Its files hold an entry
/// for each frame of the output. The read of its own writes the same files
/// of each, and warns of the cut too
#[test]
fn a_source_cut_short_is_read_out_by_the_mux_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let whole = hevc_film();
    let mut cut_film = job(dir.path(), &whole[..whole.len() - 3]);
    cut_film.tracks = vec![kept(1, 201), kept(2, 202)];
    let format = StreamFormat::Matroska;
    let matroska = reading_out(cut_film.input(), format, Some(1), dir.path(), Asked::Both);

    // a stream that ends inside the header of its last frame's slice
    let frames = x265_frames(dir.path());
    let (last, ahead) = frames.split_last().unwrap();
    let slice_at = last.iter().position(|unit| unit[0] >> 1 < 32).unwrap();
    let mut units = ahead.concat();
    units.extend_from_slice(&last[..slice_at]);
    units.push(last[slice_at][..3].to_vec());
    let path = dir.path().join("in.hevc");
    std::fs::write(&path, annex_b(&units)).unwrap();
    let cut_stream = bare_stream_job(&path);
    let bare = reading_out(&path, StreamFormat::Raw, None, dir.path(), Asked::Both);

    let beside = writing_beside(&matroska);
    let (summary, _) = dovi::convert(&beside, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        summary.read_warnings.len(),
        1,
        "{:?}",
        summary.read_warnings
    );
    let (rpus, hdr10plus) = eight_frames_entries();
    assert_entries(&beside, &rpus, &hdr10plus);

    let kept = 0..X265_FRAMES - 1;
    let of_the_stream: (Vec<u16>, Vec<u32>) = (
        kept.clone().map(level1_shown_at).collect(),
        kept.map(average_shown_at).collect(),
    );
    let beside = writing_beside(&bare);
    let (summary, _) = dovi::convert(&beside, &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        summary.read_warnings,
        ["the stream ends inside a unit. The unit is left out"]
    );
    assert_entries(&beside, &of_the_stream.0, &of_the_stream.1);
    let jobs = [
        (&cut_film, matroska, (rpus, hdr10plus)),
        (&cut_stream, bare, of_the_stream),
    ];
    for (job, conversion, (rpus, hdr10plus)) in jobs {
        let without_the_pass = run(job).unwrap();
        assert!(!without_the_pass.is_empty(), "{:?}", conversion.format);
        let warnings = run_converting(job, &converted_at(0, conversion.clone())).unwrap();
        for met in &without_the_pass {
            assert!(warnings.contains(met), "{met} is not among {warnings:?}");
        }
        assert_entries(&conversion, &rpus, &hdr10plus);
    }
}
