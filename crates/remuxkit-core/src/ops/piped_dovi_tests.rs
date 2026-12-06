//! A transport stream whose Dolby Vision RPUs no record declares: the
//! record made of its first RPU, held against a record worked out by hand
//! from the RPU's fields (Dolby Vision streams within the ISO base media
//! file format, the dvcC and dvvC boxes), and the files that are refused

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::generate::GenerateConfig;
use muxkit::{BlockAdditionMapping, MatroskaFile, id};

use super::graph::anchor;
use super::mux::muxes;
use super::remux_refusals_tests::piped_file_refused;
use super::{PipedFileRefusal, Step, compile};
use crate::mux::{Mux, Source};
use crate::probe::{BitstreamInfo, ColorInfo, DoviInfo, FfprobeValue, MediaInfo, Rational, Track};
use crate::spec::RemuxSpec;
use crate::testing::{
    self, TS_HEVC, TS_TICKS_PER_SECOND, TS_VIDEO_STREAM, TsStream, TsUnit, audio, ffmpeg_to_file,
    info, mpeg_ts, plan_context, probed, video,
};

/// What ffprobe prints of the RPU of a frame: its fields of the RPU's
/// header that name a profile
struct RpuFields {
    vdr_rpu_profile: u64,
    bl_video_full_range_flag: u64,
    vdr_bit_depth: u64,
    el_spatial_resampling_filter_flag: u64,
    disable_residual_flag: u64,
}

/// The fields of an RPU of profile 8: one layer, a base layer of limited
/// range
const PROFILE_8: RpuFields = RpuFields {
    vdr_rpu_profile: 1,
    bl_video_full_range_flag: 0,
    vdr_bit_depth: 12,
    el_spatial_resampling_filter_flag: 0,
    disable_residual_flag: 1,
};

/// A picture track of HEVC of `width` by `height` at `rate` frames a
/// second, in BT.2020 and PQ, in whose first frame ffprobe printed an RPU
/// of `fields`. The file declares no record
fn with_rpu(
    index: u32,
    (width, height): (u32, u32),
    rate: i64,
    fields: Option<RpuFields>,
) -> Track {
    let mut track = video(index);
    let Track::Video(picture) = &mut track else {
        unreachable!();
    };
    picture.common.codec = "hevc".to_owned();
    picture.common.start_secs = Some(10.0);
    (picture.width, picture.height) = (width, height);
    picture.frame_rate = Some(Rational { num: rate, den: 1 });
    picture.color = ColorInfo {
        primaries: Some("bt2020".to_owned()),
        transfer: Some("smpte2084".to_owned()),
        matrix: Some("bt2020nc".to_owned()),
        range: Some("tv".to_owned()),
    };
    let scalar = |value: u64| FfprobeValue::Scalar(value.into());
    let named = |kind: &str| {
        (
            "side_data_type".to_owned(),
            FfprobeValue::Scalar(kind.into()),
        )
    };
    let mut side_data = vec![FfprobeValue::Object(vec![named("Dolby Vision RPU Data")])];
    if let Some(fields) = fields {
        side_data.push(FfprobeValue::Object(vec![
            named("Dolby Vision Metadata"),
            ("vdr_rpu_profile".to_owned(), scalar(fields.vdr_rpu_profile)),
            (
                "bl_video_full_range_flag".to_owned(),
                scalar(fields.bl_video_full_range_flag),
            ),
            ("vdr_bit_depth".to_owned(), scalar(fields.vdr_bit_depth)),
            (
                "el_spatial_resampling_filter_flag".to_owned(),
                scalar(fields.el_spatial_resampling_filter_flag),
            ),
            (
                "disable_residual_flag".to_owned(),
                scalar(fields.disable_residual_flag),
            ),
        ]));
    }
    picture.bitstream = Some(BitstreamInfo {
        dv_rpu: true,
        ffprobe_frame: Some(Arc::new(vec![(
            "side_data_list".to_owned(),
            FfprobeValue::Array(side_data),
        )])),
        ..BitstreamInfo::default()
    });

    track
}

/// A transport stream of `tracks`
fn transport_stream(tracks: Vec<Track>) -> MediaInfo {
    let mut file = info(tracks);
    file.container.format = Some("mpegts".to_owned());
    file.container.start_secs = Some(10.0);

    file
}

/// The mux of a job that keeps every track of `file`. `None` where the
/// muxer does not write the job
fn planned(file: &MediaInfo) -> Option<Mux> {
    let spec = RemuxSpec::keeping_all(file, "in.ts", "out.mkv");
    if !muxes(&spec, std::slice::from_ref(file)) {
        return None;
    }

    let graph = compile(&spec, &plan_context(file), anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    })
}

/// The records the plan makes of the file's RPUs, by stream index
fn made(file: &MediaInfo) -> Vec<(u64, BlockAdditionMapping)> {
    let mux = planned(file).expect("the muxer writes the output");
    match &mux.sources[0] {
        Source::Remuxed(remuxing) => remuxing.dolby_vision.clone(),
        other => panic!("{other:?}"),
    }
}

/// A record of version 1.0, then 7 bits of profile, 6 of level, the flags
/// of the RPUs, the enhancement layer and the base layer, 4 bits of
/// compatibility id and zeros, 24 bytes in all. mkvmerge names it so, and
/// writes it as a dvvC past profile 7 and a dvcC up to it
fn record(
    id_type: &[u8; 4],
    profile: u16,
    level: u16,
    compatibility_id: u8,
) -> BlockAdditionMapping {
    let fields = profile << 9 | level << 3 | 0b101;
    let mut bytes = vec![1, 0];
    bytes.extend(fields.to_be_bytes());
    bytes.push(compatibility_id << 4);
    bytes.resize(24, 0);

    BlockAdditionMapping {
        id_value: None,
        name: Some("Dolby Vision configuration".to_owned()),
        id_type: u32::from_be_bytes(*id_type).into(),
        extra_data: bytes,
    }
}

/// mkvmerge's record of a transport stream of 3840 by 2160 at 120 frames a
/// second whose RPUs of profile 8 no descriptor declares: level 10, and
/// compatibility id 1 of a PQ base layer [measured]. 3840 × 2160 × 120 is
/// 995,328,000 pixels a second, the limit of level 10
#[test]
fn a_record_of_profile_8_is_made_of_the_first_rpu_of_a_track_whose_file_declares_none() {
    let mut sound = audio(1);
    sound.common_mut().unwrap().codec = "ac3".to_owned();
    let file = transport_stream(vec![with_rpu(0, (3840, 2160), 120, Some(PROFILE_8)), sound]);

    assert_eq!(made(&file), [(0, record(b"dvvC", 8, 10, 1))]);
}

/// An RPU of profile 0 over a base layer of full range is of profile 5, as
/// mkvmerge names it [measured]. Its base layer is IPT, compatible with
/// nothing. 1920 × 1080 × 60 is 124,416,000 pixels a second, the limit of
/// level 5
#[test]
fn a_record_of_profile_5_is_made_of_an_rpu_over_a_base_layer_of_full_range() {
    let profile_5 = RpuFields {
        vdr_rpu_profile: 0,
        bl_video_full_range_flag: 1,
        ..PROFILE_8
    };
    let file = transport_stream(vec![with_rpu(0, (1920, 1080), 60, Some(profile_5))]);

    assert_eq!(made(&file), [(0, record(b"dvcC", 5, 5, 0))]);
}

/// A file that declares its record gets none made: ffmpeg's stream has it
#[test]
fn a_file_that_declares_its_record_gets_none_made() {
    let mut track = with_rpu(0, (3840, 2160), 120, Some(PROFILE_8));
    let Track::Video(picture) = &mut track else {
        unreachable!();
    };
    picture.dovi = Some(DoviInfo {
        profile: 8,
        level: 10,
        rpu_present: true,
        el_present: false,
        bl_present: true,
        compat_id: 1,
    });

    assert_eq!(made(&transport_stream(vec![track])), []);
}

/// An RPU whose enhancement layer is upsampled and has a residual names
/// profile 7 with a VDR of 12 bits, and profile 4 with another. mkvmerge
/// writes the layer's HEVC configuration beside such a record [measured],
/// which ffmpeg's stream does not give. A file whose RPUs ffprobe printed
/// no field of is refused too: no profile is known. Each is refused by the
/// profile its first RPU names
#[test]
fn a_track_whose_first_rpu_names_no_profile_of_one_layer_is_refused() {
    let layered = |vdr_bit_depth| RpuFields {
        vdr_bit_depth,
        el_spatial_resampling_filter_flag: 1,
        disable_residual_flag: 0,
        ..PROFILE_8
    };
    let picture = |fields| transport_stream(vec![with_rpu(0, (3840, 2160), 24, fields)]);

    let without_a_record = |profile| PipedFileRefusal::DolbyVisionWithoutRecord {
        kind: "a transport stream",
        profile,
    };
    let refused = |file: &MediaInfo| piped_file_refused(file);
    let of_7 = refused(&picture(Some(layered(12))));
    assert_eq!(of_7, Some(without_a_record(Some(7))), "profile 7");
    let of_4 = refused(&picture(Some(layered(14))));
    assert_eq!(of_4, Some(without_a_record(Some(4))), "profile 4");
    let no_fields = refused(&picture(None));
    assert_eq!(no_fields, Some(without_a_record(None)), "no fields");
    assert!(planned(&picture(Some(PROFILE_8))).is_some());

    // a Blu-ray's enhancement layer in a track of its own, whose RPUs are
    // of profile 7 [measured]
    let mut base = video(0);
    base.common_mut().unwrap().codec = "hevc".to_owned();
    let two_layers = transport_stream(vec![base, with_rpu(1, (1920, 1080), 24, Some(layered(12)))]);
    let refusal = refused(&two_layers);
    assert_eq!(refusal, Some(without_a_record(Some(7))), "two tracks");
}

/// The NAL unit type of an access unit delimiter (ITU-T H.265, table 7-1)
const AUD_NUT: u8 = 35;

/// The access units of `count` frames of HEVC of 64 by 64 at 25 frames a
/// second that the bundle's x265 writes, each with an RPU of profile 8.1
/// after its last NAL unit. The pictures have no B picture, so each is
/// shown as it is decoded
fn hevc_with_rpus(dir: &Path, count: usize) -> Vec<Vec<u8>> {
    let x265 = "aud=1:repeat-headers=1:bframes=0:scenecut=0:keyint=1000:log-level=error";
    let count_text = count.to_string();
    let file = ffmpeg_to_file(
        dir,
        "picture.hevc",
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=64x64:rate=25",
            "-frames:v",
            &count_text,
            "-c:v",
            "libx265",
            "-preset",
            "ultrafast",
            "-x265-params",
            x265,
            "-f",
            "hevc",
        ],
    );
    let stream = std::fs::read(file).unwrap();
    // each access unit starts with the start code of its delimiter
    let starts: Vec<usize> = (0..stream.len() - 4)
        .filter(|&at| stream[at..at + 4] == [0, 0, 0, 1] && (stream[at + 4] >> 1) & 0x3F == AUD_NUT)
        .collect();
    let ends = starts.iter().skip(1).copied().chain([stream.len()]);
    let rpu = DoviRpu::profile81_config(&GenerateConfig::default()).unwrap();
    let rpu = rpu.write_hevc_unspec62_nalu().unwrap();
    let units: Vec<Vec<u8>> = (starts.iter().zip(ends))
        .map(|(start, end)| [&stream[*start..end], &[0, 0, 0, 1], &rpu].concat())
        .collect();
    assert_eq!(units.len(), count);

    units
}

/// A transport stream whose HEVC carries RPUs of profile 8.1, and whose
/// program table declares no record, through the probe, the plan and the
/// mux. 64 × 64 × 25 is 102,400 pixels a second, within level 1. The
/// pictures are not of BT.2020, so the base layer is SDR: compatibility id
/// 2
#[test]
fn a_transport_streams_hevc_gets_the_record_its_first_rpu_makes() {
    let dir = tempfile::tempdir().unwrap();
    let units = hevc_with_rpus(dir.path(), 10);
    let timed = units.iter().enumerate();
    let stream = TsStream {
        pid: 0x100,
        stream_type: TS_HEVC,
        stream_id: TS_VIDEO_STREAM,
        language: None,
        units: timed
            .map(|(n, unit)| TsUnit::at(10 * TS_TICKS_PER_SECOND + n as u64 * 3600, unit.clone()))
            .collect(),
    };
    let input = dir.path().join("in.ts");
    std::fs::write(&input, mpeg_ts(&[stream])).unwrap();
    let probe = probed(&input);
    let output = dir.path().join("out.mkv");
    let spec = RemuxSpec::keeping_all(&probe, input, output.clone());
    let graph = compile(&spec, &plan_context(&probe), anchor(&spec)).unwrap();
    let mut steps = graph.order().unwrap().into_iter();
    let mux = steps.find_map(|ix| match &graph[ix].step {
        Step::Mux(mux) => Some(mux.as_ref().clone()),
        _ => None,
    });
    let mux = mux.expect("the muxer writes the output");

    crate::mux::mux(
        &mux,
        &testing::ffmpeg(),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();

    let written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let [entry] = written.tracks() else {
        panic!("{} tracks", written.tracks().len());
    };
    // the entry as ffmpeg wrote it, and the record after it
    let mut expected = entry.clone();
    expected.set_child(id::BLOCK_ADDITION_MAPPING, None);
    expected.add_mapping(&record(b"dvvC", 8, 1, 2));
    assert_eq!(entry.data(), expected.data());
}
