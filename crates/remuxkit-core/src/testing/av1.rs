use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::extension_metadata::blocks::level253::{
    LEVEL253_FILLER_BYTE, LEVEL253_MAX_LENGTH,
};
use dolby_vision::rpu::extension_metadata::blocks::{
    ExtMetadataBlock, ExtMetadataBlockLevel1, ExtMetadataBlockLevel253,
};
use matroska_demuxer::{Frame, MatroskaFile, TrackEntry};
use muxkit::{BlockAdditionMapping, Head, Muxer, MuxerOptions, id};

use super::{
    AV1_PATTERN_FRAMES, AV1_PATTERN_RATE, AV1_PATTERN_SIZE, Element, SVT_STATIC_HDR10_PARAMS,
    cluster, encode_av1_test_pattern, ffprobe, hdr10plus_sei, hvcc, matroska, rpu_nal, run_tool,
    set_track_entry_fields, simple_block, track_entry,
};
use crate::dovi::{
    Av1RpuSize, DynamicMetadata, IvfHeader, IvfReader, IvfWriter, MetadataEdit, Nal, NalBuf,
    OBU_METADATA, OBU_SEQUENCE_HEADER, ObuBuf, SequenceHeader, T35Buf, TemporalUnit,
    TemporalUnitBuf, UnitEdits, from_hdr10plus_sei, from_rpu_nal, metadata_obu, obus,
    rewrite_metadata, shown_frame, shown_frame_metadata_start, to_rpu_nal,
};
use crate::probe::MasteringPrimaries;
use crate::spec::VideoCodec;
use crate::static_hdr10::{
    AV1_CHROMATICITY_STEPS_PER_UNIT, AV1_FLOOR_STEPS_PER_NIT, AV1_PEAK_STEPS_PER_NIT,
    ContentLightLevel, MasteringDisplay, StaticHdr10, in_steps,
};
use crate::tools::ToolProgram;

/// How many frames the synthetic AV1 source holds: two GOPs of 24
pub(crate) const DYNAMIC_HDR_AV1_FRAMES: usize = AV1_PATTERN_FRAMES;

/// The IVF header of the source: its picture's size, and its frame rate.
/// The test pattern is made at that size and rate
pub(crate) const IVF_HEADER: IvfHeader = IvfHeader {
    width: AV1_PATTERN_SIZE.0,
    height: AV1_PATTERN_SIZE.1,
    rate: AV1_PATTERN_RATE.0,
    scale: AV1_PATTERN_RATE.1,
};

/// The static HDR10 metadata of `SVT_STATIC_HDR10_PARAMS`
pub(crate) const SVT_STATIC_HDR10: StaticHdr10 = StaticHdr10 {
    mastering_display: Some(MasteringDisplay {
        primaries: MasteringPrimaries {
            red: (0.708, 0.292),
            green: (0.17, 0.797),
            blue: (0.131, 0.046),
            white_point: (0.3127, 0.329),
        },
        max_luminance: 1000.0,
        min_luminance: 0.0001,
    }),
    light_level: Some(ContentLightLevel {
        max_cll: 1000,
        max_fall: 400,
    }),
};

/// The BlockAddIDType of a Dolby Vision record of profiles 8 to 10
const DVVC: u64 = u32::from_be_bytes(*b"dvvC") as u64;

/// The first bytes of a Dolby Vision record of profile 10 with
/// compatibility id 1, at level 1. Level 1 holds the source's picture size
/// at its frame rate. The bytes are version 1.0, then the profile, the
/// level, the RPU and BL flags and the compatibility id. Zeros fill the
/// record to 24 bytes
const RECORD_10_1: [u8; 5] = [0x01, 0x00, 0x14, 0x0D, 0x10];

/// The fixture whose RPU each frame's RPU is made from. Its RPUs are of
/// profile 8
const RPU_FIXTURE: &str = "pianist";

/// The side data type of HDR10+ metadata in ffprobe's frames
const HDR10PLUS_SIDE_DATA: &str = "HDR Dynamic Metadata SMPTE2094-40 (HDR10+)";

/// The side data type of Dolby Vision metadata in ffprobe's frames
const DOLBY_VISION_SIDE_DATA: &str = "Dolby Vision Metadata";

/// The side data type of a mastering display in ffprobe's frames
const MASTERING_DISPLAY_SIDE_DATA: &str = "Mastering display metadata";

/// The side data type of a light level in ffprobe's frames
const LIGHT_LEVEL_SIDE_DATA: &str = "Content light level metadata";

/// A short AV1 track with Dolby Vision and HDR10+, in Matroska and in IVF.
/// libsvtav1 encodes it. Its GOPs hide frames and show them later. Its key
/// units carry static HDR10 metadata. Each temporal unit carries an RPU and
/// HDR10+ metadata of its own frame, before the unit's shown frame
pub(crate) struct DynamicHdrAv1Source {
    /// Its AV1 track has the av1C ffmpeg wrote, and a record of 10.1
    pub(crate) matroska: PathBuf,
    /// The Matroska file's temporal units, in IVF. A step of their times
    /// lasts a frame
    pub(crate) ivf: PathBuf,
    /// The RPU NAL written into each frame, in display order
    pub(crate) rpus: Vec<NalBuf>,
    /// The HDR10+ SEI NAL whose payload is written into each frame, in
    /// display order
    pub(crate) hdr10plus: Vec<NalBuf>,
}

impl DynamicHdrAv1Source {
    /// Writes `av1.mkv` and `av1.ivf` into `dir`. ffmpeg's encode is
    /// `svt.mkv` there
    pub(crate) fn write(ffmpeg: &ToolProgram, dir: &Path) -> DynamicHdrAv1Source {
        let encoded = dir.join("svt.mkv");
        encode_av1_test_pattern(ffmpeg, &encoded, "matroska", Some(SVT_STATIC_HDR10_PARAMS));

        let source = DynamicHdrAv1Source {
            matroska: dir.join("av1.mkv"),
            ivf: dir.join("av1.ivf"),
            rpus: (0..DYNAMIC_HDR_AV1_FRAMES).map(rpu_of_frame).collect(),
            hdr10plus: (0..DYNAMIC_HDR_AV1_FRAMES)
                .map(|index| hdr10plus_sei(DynamicHdrAv1Source::hdr10plus_average(index)))
                .collect(),
        };
        let units = source.write_with_metadata(&encoded);
        write_ivf(&source.ivf, IVF_HEADER, &units);

        source
    }

    /// The L1 average of the RPU of the frame shown at `index`
    pub(crate) fn level1_average(index: usize) -> u16 {
        1000 + index as u16
    }

    /// The average maxRGB of the HDR10+ metadata of the frame shown at
    /// `index`
    pub(crate) fn hdr10plus_average(index: usize) -> u32 {
        400 + index as u32
    }

    /// Writes `to`, a copy of the source's Matroska file whose av1C holds
    /// the first temporal unit's sequence header and metadata OBUs behind
    /// its four bytes of fields, in the unit's order. They are the static
    /// values, then the HDR10+ and the RPU. mkvmerge writes the av1C of an
    /// IVF file so [measured: mkvmerge v100]
    pub(crate) fn write_with_first_unit_in_av1c(&self, to: &Path) {
        let fields = matroska_av1_codec_private(&self.matroska)[..4].to_vec();
        let first = av1_units(&self.ivf).swap_remove(0);
        let config = (obus(&first).unwrap().into_iter())
            .filter(|obu| matches!(obu.obu_type(), OBU_SEQUENCE_HEADER | OBU_METADATA))
            .flat_map(|obu| obu.bytes.to_vec());
        let av1c = Element::Data(
            id::CODEC_PRIVATE,
            fields.into_iter().chain(config).collect(),
        );
        std::fs::copy(&self.matroska, to).unwrap();
        set_track_entry_fields(to, 1, &[(&[], av1c)]);
    }

    /// Writes ffmpeg's encode `encoded` to `self.matroska`, with the
    /// metadata written into each block and the record added to the track.
    /// Returns the blocks' new frames in file order
    fn write_with_metadata(&self, encoded: &Path) -> Vec<TemporalUnitBuf> {
        let record = BlockAdditionMapping {
            id_value: None,
            name: Some("Dolby Vision configuration".to_owned()),
            id_type: DVVC,
            extra_data: [&RECORD_10_1[..], &[0; 24 - RECORD_10_1.len()]].concat(),
        };

        let mut sequence = SequenceHeader::default();
        let mut units = Vec::new();
        write_av1_track_with_new_frames(
            encoded,
            &self.matroska,
            Some(&record),
            |decoded, frame| {
                // each unit shows one frame, so the blocks' decode order is the
                // frames' display order
                let rpu = from_rpu_nal(&self.rpus[decoded], Av1RpuSize::Any).unwrap();
                let hdr10plus = from_hdr10plus_sei(&self.hdr10plus[decoded]).unwrap();
                let edits = UnitEdits {
                    rpu: MetadataEdit::Write(&rpu),
                    hdr10plus: MetadataEdit::Write(&hdr10plus),
                };
                let unit = rewrite_metadata(frame, &mut sequence, edits).unwrap();
                units.push(unit.clone());

                unit
            },
        );
        assert_eq!(units.len(), DYNAMIC_HDR_AV1_FRAMES, "one block per frame");

        units
    }
}

/// Writes `output`, by the crate's muxer, with the first AV1 track of the
/// Matroska file `source` alone. Each packet keeps its time, its duration
/// and its flags. `make` makes each of the track's frames, given its index
/// in file order and the frame. The track's entry takes `record` where one
/// is given
pub(crate) fn write_av1_track_with_new_frames(
    source: &Path,
    output: &Path,
    record: Option<&BlockAdditionMapping>,
    mut make: impl FnMut(usize, TemporalUnit) -> TemporalUnitBuf,
) {
    let input = BufReader::new(File::open(source).unwrap());
    let mut file = muxkit::MatroskaFile::open(input).unwrap();
    let of_av1 = |entry: &&muxkit::TrackEntry| entry.child(id::CODEC_ID) == Some(b"V_AV1");
    let mut entry = (file.tracks().iter().find(of_av1))
        .expect("an AV1 track")
        .clone();
    let number = entry.number().expect("the track's number");
    if let Some(record) = record {
        entry.add_mapping(record);
    }
    file.read_tracks(&[number]);

    let mut head = Head::new(MuxerOptions::new(crate::APP));
    let track = head.add_track(entry).unwrap();
    let mut muxer = Muxer::start(File::create(output).unwrap(), head).unwrap();
    let mut index = 0;
    while let Some((_, read)) = file.next_packet().unwrap() {
        let frame = make(index, read.frames.iter().next().expect("a frame"));
        index += 1;
        let mut packet = read;
        packet.frames = muxkit::Frames::one(&frame);
        muxer.write(track, &packet).unwrap();
    }

    muxer.finish().unwrap();
}

/// Writes `plain.ivf` into `dir` and returns its path. It is the picture of
/// `DynamicHdrAv1Source` as libsvtav1 encodes it, without static HDR10
/// metadata and without dynamic metadata
pub(crate) fn plain_av1_ivf(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let path = dir.join("plain.ivf");
    encode_av1_test_pattern(ffmpeg, &path, "ivf", None);

    path
}

/// The RPU NAL of the frame shown at `index`: the fixture's, with the L1
/// average `DynamicHdrAv1Source::level1_average(index)`
fn rpu_of_frame(index: usize) -> NalBuf {
    let mut rpu = DoviRpu::parse_unspec62_nalu(&rpu_nal(RPU_FIXTURE)).unwrap();
    let dm = (rpu.vdr_dm_data.as_mut()).expect("the fixture's RPU has DM data");
    let Some(ExtMetadataBlock::Level1(level1)) = dm.get_block(1) else {
        panic!("the fixture's RPU has no L1 block");
    };

    let level1 = ExtMetadataBlockLevel1 {
        avg_pq: DynamicHdrAv1Source::level1_average(index),
        ..level1.clone()
    };
    dm.replace_metadata_block(ExtMetadataBlock::Level1(level1))
        .unwrap();
    rpu.modified = true;

    rpu.write_hevc_unspec62_nalu().unwrap()
}

/// The RPU NAL of the frame shown at `index`, past the 512 bytes that
/// ffmpeg's AV1 decoders read. It is `rpu_of_frame(index)` with six level
/// 253 blocks of filler bytes, 612 bytes long
pub(crate) fn rpu_of_more_than_512_bytes(index: usize) -> NalBuf {
    let mut rpu = DoviRpu::parse_unspec62_nalu(&rpu_of_frame(index)).unwrap();
    let dm = (rpu.vdr_dm_data.as_mut()).expect("the fixture's RPU has DM data");
    for _ in 0..6 {
        let filler = ExtMetadataBlockLevel253 {
            bytes: vec![LEVEL253_FILLER_BYTE; LEVEL253_MAX_LENGTH],
        };
        dm.add_metadata_block(ExtMetadataBlock::Level253(filler))
            .unwrap();
    }

    rpu.modified = true;

    rpu.write_hevc_unspec62_nalu().unwrap()
}

/// The L1 average of the RPU NAL `rpu`. Panics on an RPU without DM data
/// or without an L1 block
pub(crate) fn rpu_level1_average(rpu: Nal) -> u16 {
    let rpu = DoviRpu::parse_unspec62_nalu(rpu).unwrap();
    let dm = (rpu.vdr_dm_data.as_ref()).expect("the RPU has DM data");
    let Some(ExtMetadataBlock::Level1(level1)) = dm.get_block(1) else {
        panic!("the RPU has no L1 block");
    };

    level1.avg_pq
}

/// The metadata OBU of the RPU of the fixture `name`
pub(crate) fn rpu_obu(name: &str) -> ObuBuf {
    obu_of_rpu_nal(&rpu_nal(name))
}

/// The metadata OBU of the RPU NAL `rpu`
pub(crate) fn obu_of_rpu_nal(rpu: Nal) -> ObuBuf {
    metadata_obu(&from_rpu_nal(rpu, Av1RpuSize::Any).unwrap())
}

/// The metadata OBU of the HDR10+ metadata of `hdr10plus_frame(average)`
pub(crate) fn hdr10plus_obu(average: u32) -> ObuBuf {
    metadata_obu(&from_hdr10plus_sei(&hdr10plus_sei(average)).unwrap())
}

/// A Matroska file with `units` as the blocks of its AV1 track 1, whose
/// CodecPrivate is `av1c`, and an HEVC track 2 without blocks. The blocks'
/// timecodes count up from 0
pub(crate) fn matroska_av1(av1c: &[u8], units: &[TemporalUnitBuf]) -> Vec<u8> {
    let timed: Vec<(i16, TemporalUnit)> = (units.iter().enumerate())
        .map(|(n, unit)| (n as i16, &unit[..]))
        .collect();

    matroska_av1_timed(av1c, &timed)
}

/// `matroska_av1` with each block's timecode given. A tick lasts a
/// millisecond. Each track's picture has the size of `IVF_HEADER`
pub(crate) fn matroska_av1_timed(av1c: &[u8], units: &[(i16, TemporalUnit)]) -> Vec<u8> {
    let picture = vec![
        Element::uint(id::PIXEL_WIDTH, IVF_HEADER.width.into()),
        Element::uint(id::PIXEL_HEIGHT, IVF_HEADER.height.into()),
    ];
    let video = |number, codec: VideoCodec, codec_private: Vec<u8>| {
        let fields = vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, codec.codec_id().as_bytes().to_vec()),
            Element::Data(id::CODEC_PRIVATE, codec_private),
            Element::Master(id::VIDEO, picture.clone()),
        ];
        track_entry(number, 100 + number, fields)
    };
    let tracks = vec![
        video(1, VideoCodec::Av1, av1c.to_vec()),
        video(2, VideoCodec::Hevc, hvcc(&[])),
    ];
    let info = vec![
        Element::uint(id::TIMESTAMP_SCALE, 1_000_000),
        Element::Data(id::MUXING_APP, b"test".to_vec()),
        Element::Data(id::WRITING_APP, b"test".to_vec()),
    ];
    let blocks = (units.iter())
        .map(|(timecode, unit)| simple_block(1, *timecode, unit))
        .collect();

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, tracks),
        cluster(0, blocks),
    ])
}

/// Writes `units` to the IVF file `path` with `header`. Unit *i* is at
/// time *i*, counted in frames of the header's rate
pub(crate) fn write_ivf(path: &Path, header: IvfHeader, units: &[TemporalUnitBuf]) {
    let times: Vec<u64> = (0..units.len() as u64).collect();
    write_ivf_at(path, header, units, &times);
}

/// Writes `units` to the IVF file `path` with `header`, each at its time of
/// `times`, counted in steps of the header's rate
pub(crate) fn write_ivf_at(
    path: &Path,
    header: IvfHeader,
    units: &[TemporalUnitBuf],
    times: &[u64],
) {
    let mut ivf = IvfWriter::new(File::create(path).unwrap(), header).unwrap();
    for (unit, &time) in units.iter().zip(times) {
        ivf.write_frame(time, unit).unwrap();
    }

    ivf.finish().unwrap();
}

/// The Matroska file `file` with the entry of its first AV1 track
fn av1_track<R: Read + Seek>(file: R) -> (MatroskaFile<R>, TrackEntry) {
    let matroska = MatroskaFile::open(file).unwrap();
    let entry = (matroska.tracks().iter())
        .find(|track| track.codec_id() == VideoCodec::Av1.codec_id())
        .expect("the file has an AV1 track")
        .clone();

    (matroska, entry)
}

/// The temporal units of the AV1 track of `file`, in display order. Each
/// unit shows one frame, so the file's order is the display order. An IVF
/// file's units keep their temporal delimiters. Of a Matroska file, the
/// units are its first AV1 track's frames
pub(crate) fn av1_units(file: &Path) -> Vec<TemporalUnitBuf> {
    let bytes = std::fs::read(file).unwrap();
    if bytes.starts_with(b"DKIF") {
        let mut ivf = IvfReader::new(&bytes[..]).unwrap();
        let mut units = Vec::new();
        while let Some(frame) = ivf.next_frame().unwrap() {
            units.push(frame.unit);
        }

        return units;
    }

    let (mut matroska, entry) = av1_track(Cursor::new(bytes));
    let mut frame = Frame::default();
    let mut units = Vec::new();
    while matroska.next_frame(&mut frame).unwrap() {
        if frame.track == entry.track_number().get() {
            units.push(std::mem::take(&mut frame.data));
        }
    }

    units
}

/// The CodecPrivate of the first AV1 track of the Matroska file `file`: its
/// av1C
pub(crate) fn matroska_av1_codec_private(file: &Path) -> Vec<u8> {
    let (_, entry) = av1_track(BufReader::new(File::open(file).unwrap()));

    entry.codec_private().expect("an av1C").to_vec()
}

/// The dynamic HDR metadata of one metadata OBU
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DynamicMetadataObu {
    /// HDR10+ metadata, as its T.35 payload
    Hdr10Plus(T35Buf),
    /// An RPU, as its NAL
    Rpu(NalBuf),
}

/// The dynamic HDR metadata of the shown frame of each of `units`, in
/// display order. `units` are a track's temporal units in file order. Each
/// unit's metadata is listed in the unit's order. Panics on a metadata OBU
/// before its unit's sequence header or before a hidden frame (HDR10+ AV1
/// 2.2.2). Panics on one after the shown frame. Panics on a unit or an RPU
/// that cannot be read
pub(crate) fn shown_frame_metadata(units: &[TemporalUnitBuf]) -> Vec<Vec<DynamicMetadataObu>> {
    let mut sequence = SequenceHeader::default();

    (units.iter().enumerate())
        .map(|(index, unit)| {
            let found = obus(unit).unwrap();
            sequence = sequence.in_force_after(&found).unwrap();
            let shown = shown_frame(&found, sequence).unwrap();
            let place = shown_frame_metadata_start(&found, shown)..shown;
            (found.iter().enumerate())
                .filter_map(|(at, obu)| {
                    let metadata = obu.dynamic_metadata().unwrap()?;
                    assert!(
                        place.contains(&at),
                        "unit {index} has dynamic metadata at OBU {at}, outside {place:?}"
                    );
                    Some(match metadata {
                        DynamicMetadata::Hdr10Plus(t35) => {
                            DynamicMetadataObu::Hdr10Plus(t35.to_vec())
                        }
                        DynamicMetadata::Rpu(t35) => {
                            DynamicMetadataObu::Rpu(to_rpu_nal(t35).unwrap())
                        }
                    })
                })
                .collect()
        })
        .collect()
}

/// The dynamic HDR metadata that a decode gives one frame, as its side
/// data
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedFrameMetadata {
    /// The average maxRGB of each HDR10+ entry. The read panics on an entry
    /// of more than one window
    pub(crate) hdr10plus_averages: Vec<u32>,
    /// How many Dolby Vision metadata entries the frame has. ffprobe shows
    /// no L1 block of them
    pub(crate) dolby_vision_entries: usize,
}

/// The frames ffprobe gives a track, as JSON
#[derive(serde::Deserialize)]
struct Frames {
    frames: Vec<DecodedFrame>,
}

/// One frame ffprobe gives a track, with its side data
#[derive(serde::Deserialize)]
struct DecodedFrame {
    #[serde(default)]
    side_data_list: Vec<SideData>,
}

/// One entry of a frame's side data, as ffprobe writes it. An entry fills
/// the fields of its own kind, and leaves the rest `None`
#[derive(serde::Deserialize)]
struct SideData {
    side_data_type: String,
    /// ffprobe writes one for each window of HDR10+ metadata, each under
    /// this name
    average_maxrgb: Option<String>,
    red_x: Option<String>,
    red_y: Option<String>,
    green_x: Option<String>,
    green_y: Option<String>,
    blue_x: Option<String>,
    blue_y: Option<String>,
    white_point_x: Option<String>,
    white_point_y: Option<String>,
    min_luminance: Option<String>,
    max_luminance: Option<String>,
    max_content: Option<u32>,
    max_average: Option<u32>,
}

/// The frames of the AV1 track of `file`, in display order, as the linked
/// ffprobe decodes them through libdav1d
fn dav1d_frames(file: &Path) -> Vec<DecodedFrame> {
    let file = file.to_str().expect("a temporary path is UTF-8");
    let decode = ["-v", "error", "-c:v", "libdav1d", "-select_streams", "v:0"];
    let shown = ["-show_frames", "-of", "json", file];
    let (json, _) = run_tool(&ffprobe(), &[&decode[..], &shown].concat());
    let frames: Frames = serde_json::from_str(&json).unwrap();

    frames.frames
}

/// The dynamic HDR metadata of each frame of the AV1 track of `file`, in
/// display order. The linked ffprobe decodes the track through libdav1d
pub(crate) fn dav1d_frame_metadata(file: &Path) -> Vec<DecodedFrameMetadata> {
    (dav1d_frames(file).iter())
        .map(|frame| {
            let of_type = |side_data_type: &'static str| {
                (frame.side_data_list.iter())
                    .filter(move |entry| entry.side_data_type == side_data_type)
            };
            let hdr10plus_averages = of_type(HDR10PLUS_SIDE_DATA)
                .map(|entry| average_maxrgb(entry.average_maxrgb.as_deref()))
                .collect();

            DecodedFrameMetadata {
                hdr10plus_averages,
                dolby_vision_entries: of_type(DOLBY_VISION_SIDE_DATA).count(),
            }
        })
        .collect()
}

/// The static HDR10 metadata that a decode gives one frame, as its side
/// data. libdav1d gives each frame the values of the last key unit that
/// held them
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DecodedStaticHdr10 {
    /// The mastering display's coordinates, red's, green's, blue's and the
    /// white point's, each x then y. Its floor and its peak follow. Each is
    /// a fraction in AV1's steps, as ffprobe writes it: `46399/65536`
    pub(crate) mastering_display: Option<Vec<String>>,
    /// MaxCLL and MaxFALL
    pub(crate) light_level: Option<(u32, u32)>,
}

impl DecodedStaticHdr10 {
    /// What a decode gives a frame whose key unit holds the metadata OBUs
    /// of `hdr10`, as `dovi::static_hdr10_obus` writes them. Each value is
    /// rounded to its nearest step of AV1's
    pub(crate) fn of(hdr10: StaticHdr10) -> DecodedStaticHdr10 {
        let in_steps_of = |value: f64, steps: f64| format!("{}/{steps}", in_steps(value, steps));
        let mastering_display = hdr10.mastering_display.map(|display| {
            let coordinates = (display.primaries.coordinates())
                .map(|coordinate| in_steps_of(coordinate, AV1_CHROMATICITY_STEPS_PER_UNIT));
            let floor = in_steps_of(display.min_luminance, AV1_FLOOR_STEPS_PER_NIT);
            let peak = in_steps_of(display.max_luminance, AV1_PEAK_STEPS_PER_NIT);
            coordinates.chain([floor, peak]).collect()
        });

        DecodedStaticHdr10 {
            mastering_display,
            light_level: (hdr10.light_level).map(|light| (light.max_cll, light.max_fall)),
        }
    }
}

/// The static HDR10 metadata of each frame of the AV1 track of `file`, in
/// display order. The linked ffprobe decodes the track through libdav1d
pub(crate) fn dav1d_static_hdr10(file: &Path) -> Vec<DecodedStaticHdr10> {
    let decoded = |frame: &DecodedFrame| {
        let mut values = DecodedStaticHdr10::default();
        for entry in &frame.side_data_list {
            match entry.side_data_type.as_str() {
                MASTERING_DISPLAY_SIDE_DATA => {
                    let fields = [
                        &entry.red_x,
                        &entry.red_y,
                        &entry.green_x,
                        &entry.green_y,
                        &entry.blue_x,
                        &entry.blue_y,
                        &entry.white_point_x,
                        &entry.white_point_y,
                        &entry.min_luminance,
                        &entry.max_luminance,
                    ];
                    // a field ffprobe leaves out matches no written value
                    let fields = fields.map(|field| field.clone().unwrap_or_default());
                    values.mastering_display = Some(fields.to_vec());
                }
                LIGHT_LEVEL_SIDE_DATA => {
                    values.light_level = entry.max_content.zip(entry.max_average);
                }
                _ => {}
            }
        }

        values
    };

    dav1d_frames(file).iter().map(decoded).collect()
}

/// The average maxRGB that ffprobe writes as `average`. It is a fraction
/// of 100000, as `400/100000`
fn average_maxrgb(average: Option<&str>) -> u32 {
    let average = average.expect("an average maxRGB");
    let (numerator, denominator) = average.split_once('/').expect("a fraction");
    assert_eq!(denominator, "100000", "the unit of an average maxRGB");

    numerator.parse().unwrap()
}
