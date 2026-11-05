use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use hevc_parser::HevcParser;
use hevc_parser::hevc::{
    NAL_AUD, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_UNSPEC62, NAL_UNSPEC63, NAL_VPS, NALUnit,
};
use hevc_parser::io::IoProcessor;

use super::bare_hevc::{self, Counted};
use super::matroska::{Record, units};
use super::obu::{self, DynamicMetadata};
use super::source::Source;
use super::{CHUNK, Nal, NalBuf, StreamFormat, T35, TemporalUnit, Unit, rpu_info, sei, sps, t35};
use crate::matroska::Frame;
use crate::probe::colour_names::sample_location_name;
use crate::probe::{CodedHeaders, CodedLevel, RpuInfo};

/// How far into a bare stream the first access unit is looked for
const LIMIT: usize = 64 << 20;

/// What the probe reads of the first access unit of an HEVC track
#[derive(Debug, Default, PartialEq)]
pub(crate) struct HevcStart {
    /// The first RPU of the unit. Its `el_units` says whether that unit
    /// holds NAL units of the enhancement layer. Its `rpus_in_access_unit`
    /// counts the unit's RPUs
    pub(crate) rpu: Option<RpuInfo>,
    /// Nanoseconds a frame lasts by the first SPS's timing. Only a bare
    /// stream gives it, since a container declares its own
    pub(crate) frame_duration: Option<u64>,
    /// The tier and the level of the first SPS. A track's SPS is the one
    /// in its configuration record, else the first access unit's
    pub(crate) level: Option<CodedLevel>,
    /// What the first SPS and the SEI of the first access unit code. A
    /// track adds the SEI of its configuration record. `None` when the
    /// stream cannot be read
    pub(crate) coded: Option<CodedHeaders>,
}

/// What the start of the HEVC stream of `input` says. `track` is the
/// number of a Matroska file's track, and `None` picks its first HEVC
/// track. A value is `None` when the stream does not give it, or the file
/// cannot be read. Every value is `None` for an IVF file, which holds AV1
/// alone. The probe reads the first unit of an AV1 track itself. Every
/// value is `None` for an MP4 file too: the probe reads an MP4 track's
/// start with the file's movie (`probe::mp4_tracks`)
pub(crate) fn hevc_track_start(
    input: &Path,
    format: StreamFormat,
    track: Option<u64>,
) -> HevcStart {
    match format {
        StreamFormat::Raw => bare_hevc_start(input),
        StreamFormat::Matroska => matroska_hevc_start(input, track),
        StreamFormat::Ivf | StreamFormat::Mp4 => HevcStart::default(),
    }
}

/// The start of Matroska track `track` of `input`, as `hevc_start` reads
/// it out of the track's configuration record and its first block
fn matroska_hevc_start(input: &Path, track: Option<u64>) -> HevcStart {
    let Ok(mut source) = Source::open(input, track) else {
        return HevcStart::default();
    };
    let parameter_sets = source.parameter_sets().to_vec();
    let record_seis = source.prefix_seis().to_vec();
    let block = source.next().ok().flatten();

    hevc_start(
        &parameter_sets,
        &record_seis,
        block.as_ref().map(|block| &block.nals[..]),
    )
}

/// The start of an HEVC track whose configuration record is `hvcc` and
/// whose first frame is `first_frame`, as `hevc_start` reads it. Every
/// value is `None` for a record that cannot be read
pub(crate) fn hevc_start_of_record(hvcc: &[u8], first_frame: Option<Frame>) -> HevcStart {
    let Ok(record) = Record::parse(hvcc) else {
        return HevcStart::default();
    };
    let first_unit = first_frame.map(|frame| units(frame, record.length_size));

    hevc_start(
        &record.parameter_sets,
        &record.prefix_seis,
        first_unit.as_deref(),
    )
}

/// The first RPU of an HEVC track's first access unit `first_unit`, and
/// the level of the first SPS. `parameter_sets` and `record_seis` are the
/// configuration record's. The SPS is the record's first, else the access
/// unit's. A record of `hev1` may hold no SPS. The coded headers are that
/// SPS's, with the SEI of the record and of the access unit. Without an
/// access unit, the record alone gives the level and the coded headers
fn hevc_start(
    parameter_sets: &[NalBuf],
    record_seis: &[NalBuf],
    first_unit: Option<Unit>,
) -> HevcStart {
    let in_band = first_unit.into_iter().flatten().copied();
    let sps = (parameter_sets.iter().map(Vec::as_slice))
        .chain(in_band)
        .find(|nal| is_type(nal, NAL_SPS));
    let level = sps.and_then(sps::coded_level);
    let Some(first_unit) = first_unit else {
        return HevcStart {
            level,
            coded: Some(coded_headers(sps, record_seis.iter())),
            ..HevcStart::default()
        };
    };
    let unit_seis = (first_unit.iter()).filter(|nal| is_type(nal, NAL_SEI_PREFIX));
    let seis: Vec<NalBuf> = (unit_seis.map(|nal| nal.to_vec()))
        .chain(record_seis.iter().cloned())
        .collect();
    let coded = coded_headers(sps, seis.iter());

    let rpus = || (first_unit.iter().copied()).filter(|&nal| is_rpu(nal));
    let el_units = first_unit.iter().copied().any(is_el_unit);
    let rpu = rpus().find_map(rpu_info).map(|rpu| RpuInfo {
        el_units,
        rpus_in_access_unit: u8::try_from(rpus().count()).unwrap_or(u8::MAX),
        ..rpu
    });

    HevcStart {
        rpu,
        frame_duration: None,
        level,
        coded: Some(coded),
    }
}

/// What `sps` and the SEI prefix NALs `seis` code. The values of the
/// first NAL that holds one stay
fn coded_headers<'a>(sps: Option<Nal>, seis: impl Iterator<Item = &'a NalBuf>) -> CodedHeaders {
    let signal = sps.and_then(sps::vui_signal).unwrap_or_default();
    let [primaries, transfer, matrix] = signal.colour.map_or([None; 3], |colour| colour.map(Some));
    let hdr10 = (seis.filter_map(|nal| sei::static_hdr10_of(nal)))
        .reduce(|values, later| values.filled_from(later));

    CodedHeaders {
        primaries,
        transfer,
        matrix,
        full_range: signal.full_range,
        chroma_location: signal.siting.and_then(sample_location_name),
        hdr10,
    }
}

/// Whether `nal` is a NAL unit of type `kind`
fn is_type(nal: Nal, kind: u8) -> bool {
    nal.first().is_some_and(|b| b >> 1 == kind)
}

/// What the first readable RPU of the AV1 temporal unit `unit` says. The
/// RPU's metadata OBU may lie anywhere in the unit. Its
/// `rpus_in_access_unit` counts the unit's RPUs. `None` without a readable
/// RPU, and for a unit that cannot be split into OBUs
pub(crate) fn av1_unit_rpu(unit: TemporalUnit) -> Option<RpuInfo> {
    let obus = obu::obus(unit).ok()?;
    // a metadata OBU that cannot be read is passed over, as dav1d drops it
    let rpus: Vec<T35> = (obus.iter())
        .filter_map(|found| match found.dynamic_metadata() {
            Ok(Some(DynamicMetadata::Rpu(payload))) => Some(payload),
            _ => None,
        })
        .collect();
    let rpu = (rpus.iter()).find_map(|&payload| rpu_info(&t35::to_rpu_nal(payload).ok()?))?;

    Some(RpuInfo {
        rpus_in_access_unit: u8::try_from(rpus.len()).unwrap_or(u8::MAX),
        ..rpu
    })
}

fn is_rpu(nal: Nal) -> bool {
    is_type(nal, NAL_UNSPEC62)
}

/// Whether `nal` is a unit of the enhancement layer, wrapped in NAL type 63
fn is_el_unit(nal: Nal) -> bool {
    is_type(nal, NAL_UNSPEC63)
}

/// The first RPU, the frame duration, the level and the coded headers of
/// the bare HEVC stream `input`. Each is `None` when the stream does not
/// give it, or cannot be read
fn bare_hevc_start(input: &Path) -> HevcStart {
    let Ok(file) = File::open(input) else {
        return HevcStart::default();
    };
    let mut reader = Counted::new(BufReader::with_capacity(CHUNK, file));
    let mut finder = Finder {
        input: input.to_owned(),
        slices: 0,
        bytes: 0,
        rpu: None,
        el_units: false,
        rpus: 0,
        sps: None,
        seis: Vec::new(),
    };
    // the finder stops the read with an error at the end of the first
    // access unit
    let _ = bare_hevc::split(&mut reader, &mut finder, false);
    let (el_units, rpus) = (finder.el_units, finder.rpus);
    let sps = finder.sps.as_deref();

    HevcStart {
        rpu: finder.rpu.map(|rpu| RpuInfo {
            el_units,
            rpus_in_access_unit: rpus,
            ..rpu
        }),
        frame_duration: sps.and_then(sps::frame_duration_nanos),
        level: sps.and_then(sps::coded_level),
        coded: Some(coded_headers(sps, finder.seis.iter())),
    }
}

/// Reads the first access unit of a bare stream for its RPU, its
/// enhancement layer's NAL units, its first SPS and its SEI prefix NALs.
/// It stops at the end of that access unit
struct Finder {
    input: PathBuf,
    slices: u32,
    bytes: usize,
    /// The first RPU of the access unit
    rpu: Option<RpuInfo>,
    /// Whether the access unit holds NAL units of the enhancement layer
    el_units: bool,
    /// How many RPUs the access unit holds
    rpus: u8,
    /// The first SPS
    sps: Option<NalBuf>,
    /// The SEI prefix NALs of the access unit
    seis: Vec<NalBuf>,
}

impl IoProcessor for Finder {
    fn input(&self) -> &PathBuf {
        &self.input
    }

    fn update_progress(&mut self, _delta: u64) {}

    fn process_nals(
        &mut self,
        _parser: &HevcParser,
        nals: &[NALUnit],
        chunk: &[u8],
    ) -> anyhow::Result<()> {
        for nal in nals {
            let data = &chunk[nal.start..nal.end];
            let Some(&first) = data.first() else {
                continue;
            };
            let kind = first >> 1;
            // a slice after a slice with the first-slice flag set, or any
            // leading NAL of an access unit: the first one is over
            let next_unit = self.slices > 0
                && ((NALUnit::is_type_slice(kind) && data.get(2).is_some_and(|b| b & 0x80 != 0))
                    || matches!(kind, NAL_AUD | NAL_VPS | NAL_SPS | NAL_PPS | NAL_SEI_PREFIX));
            if next_unit {
                anyhow::bail!("done");
            }

            match kind {
                NAL_UNSPEC62 => {
                    self.rpus = self.rpus.saturating_add(1);
                    if self.rpu.is_none() {
                        self.rpu = rpu_info(data);
                    }
                }
                NAL_UNSPEC63 => self.el_units = true,
                NAL_SPS if self.sps.is_none() => self.sps = Some(data.to_vec()),
                NAL_SEI_PREFIX => self.seis.push(data.to_vec()),
                _ if NALUnit::is_type_slice(kind) => self.slices += 1,
                _ => {}
            }
        }
        self.bytes += chunk.len();
        if self.bytes > LIMIT {
            anyhow::bail!("done");
        }
        Ok(())
    }

    fn finalize(&mut self, _parser: &HevcParser) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::obu::{TEMPORAL_DELIMITER, metadata_obu};
    use super::super::obu_tests::{rpu_t35, shown, unit};
    use super::super::sei::static_hdr10_nals;
    use super::super::sps::tests::AMF_SPS;
    use super::*;
    use crate::probe::{DvProfile, Enhancement, HdrFormat, Tier};
    use crate::static_hdr10::tests::{P3_1000_HDR10, P3_1000_PROBED};
    use crate::testing::av1::{DynamicHdrAv1Source, hdr10plus_obu, rpu_obu};
    use crate::testing::{self, annex_b, matroska_hevc, probed, rpu_nal};

    /// The first RPU of the HEVC stream of `input`, as the probe reads it
    fn first_rpu(input: &Path, format: StreamFormat, track: Option<u64>) -> Option<RpuInfo> {
        hevc_track_start(input, format, track).rpu
    }

    const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10];
    const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
    const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];

    #[test]
    fn the_first_rpu_of_a_bare_stream_is_read_and_a_stream_without_one_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let rpu = rpu_nal("transformers");

        let with = write("dv.hevc", &annex_b(&[IDR, &rpu, EL, TRAIL, &rpu, EL]));
        let info = first_rpu(&with, StreamFormat::Raw, None).unwrap();
        assert_eq!(
            (info.profile, info.enhancement, info.el_units),
            (7, Some(Enhancement::Fel), true)
        );

        // the EL's units count anywhere in the first access unit, and only
        // there
        let el_units = |name, nals: &[Nal]| {
            let path = write(name, &annex_b(nals));
            first_rpu(&path, StreamFormat::Raw, None).map(|info| info.el_units)
        };
        assert_eq!(
            el_units("el-first.hevc", &[IDR, EL, &rpu, TRAIL]),
            Some(true)
        );
        assert_eq!(
            el_units("no-el.hevc", &[IDR, &rpu, TRAIL, &rpu]),
            Some(false)
        );
        assert_eq!(
            el_units("late-el.hevc", &[IDR, &rpu, TRAIL, EL]),
            Some(false)
        );

        // two access units without an RPU, then one: the search ends
        // with the first unit
        let late = write("late.hevc", &annex_b(&[IDR, &[0x26, 0x01, 0x80], &rpu]));
        assert_eq!(first_rpu(&late, StreamFormat::Raw, None), None);
        let plain = write("plain.hevc", &annex_b(&[IDR, TRAIL, TRAIL]));
        assert_eq!(first_rpu(&plain, StreamFormat::Raw, None), None);
        assert_eq!(
            first_rpu(&write("empty.hevc", b""), StreamFormat::Raw, None),
            None
        );
        assert_eq!(
            first_rpu(&dir.path().join("none.hevc"), StreamFormat::Raw, None),
            None
        );
        // a start code with no NAL behind it: no panic, no RPU
        let empty_unit = write("empty-unit.hevc", &annex_b(&[&[], IDR, &rpu]));
        assert_eq!(first_rpu(&empty_unit, StreamFormat::Raw, None), None);
        assert_eq!(first_rpu(&plain, StreamFormat::Matroska, None), None);
    }

    #[test]
    fn a_bare_streams_frame_duration_is_its_first_sps_timing() {
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("in.hevc");
        testing::hevc_source(&testing::ffmpeg(), &[], &["-f", "hevc"], &stream);
        // 1001/24000 s, in whole nanoseconds
        let start = bare_hevc_start(&stream);
        assert_eq!((start.rpu, start.frame_duration), (None, Some(41_708_333)));
        assert!(start.level.is_some(), "the SPS codes a level");

        let probe = probed(&stream);
        let level = probe.video(0).and_then(|video| video.level.as_ref());
        assert!(level.is_some_and(|level| level.tier.is_some()), "{level:?}");
        let header = probe.video(0).and_then(|video| video.header.as_ref());
        assert_eq!(
            header.and_then(|header| header.default_duration),
            Some(41_708_333)
        );
    }

    #[test]
    fn the_first_rpu_of_a_matroska_track_is_read_out_of_its_first_block() {
        let dir = tempfile::tempdir().unwrap();
        let rpu = rpu_nal("transformers");
        let path = dir.path().join("in.mkv");
        std::fs::write(&path, matroska_hevc(&[], &[&[IDR, &rpu, EL], &[TRAIL]])).unwrap();
        let profile = |track| first_rpu(&path, StreamFormat::Matroska, track).map(|r| r.profile);
        assert_eq!(profile(Some(1)), Some(7));
        assert_eq!(profile(None), Some(7));
        assert_eq!(profile(Some(2)), None);

        // the EL's units count anywhere in the first block, and only there
        let el_units = |blocks: &[&[Nal]]| {
            std::fs::write(&path, matroska_hevc(&[], blocks)).unwrap();
            first_rpu(&path, StreamFormat::Matroska, None).map(|info| info.el_units)
        };
        assert_eq!(el_units(&[&[IDR, &rpu, EL], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, EL, &rpu], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, &rpu], &[TRAIL, EL]]), Some(false));

        // the search ends with the first block
        std::fs::write(&path, matroska_hevc(&[], &[&[IDR], &[TRAIL, &rpu]])).unwrap();
        assert_eq!(profile(None), None);
    }

    #[test]
    fn a_matroska_tracks_level_and_coded_headers_are_its_records_and_first_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("in.mkv");
        let seis = static_hdr10_nals(P3_1000_HDR10);
        let [light_level, display] = &seis[..] else {
            panic!("a NAL each")
        };
        // the record holds the SPS and the light level, the first block the
        // mastering display
        let start = |blocks: &[&[Nal]]| {
            let file = matroska_hevc(&[AMF_SPS, light_level], blocks);
            std::fs::write(&path, file).unwrap();
            hevc_track_start(&path, StreamFormat::Matroska, None)
        };
        let main = CodedLevel {
            code: 156,
            tier: Tier::Main,
        };

        let started = start(&[&[display, IDR], &[TRAIL]]);
        assert_eq!(started.level, Some(main));
        let coded = started.coded.unwrap();
        assert_eq!(
            (coded.primaries, coded.transfer, coded.matrix),
            (Some(9), Some(16), Some(9))
        );
        assert_eq!(coded.chroma_location, None, "the SPS declares no siting");
        assert_eq!(coded.hdr10, Some(P3_1000_PROBED));

        // a track without blocks has its record alone
        let unblocked = start(&[]);
        assert_eq!(unblocked.level, Some(main));
        let hdr10 = unblocked.coded.and_then(|coded| coded.hdr10).unwrap();
        assert_eq!(
            (hdr10.max_cll, hdr10.mastering_primaries),
            (Some(1000), None)
        );
    }

    #[test]
    fn the_first_rpu_of_an_av1_unit_is_read_wherever_it_lies() {
        let rpu = rpu_obu("pianist");
        // the RPU comes back as its NAL says
        let expected = rpu_info(&rpu_nal("pianist")).unwrap();

        let delimiter = TEMPORAL_DELIMITER.to_vec();
        let delimited = unit(&[delimiter, hdr10plus_obu(400), rpu.clone(), shown()]);
        assert_eq!(av1_unit_rpu(&delimited), Some(expected));
        let two_after_the_frame = unit(&[shown(), rpu.clone(), rpu_obu("green-mile")]);
        let info = av1_unit_rpu(&two_after_the_frame).unwrap();
        assert_eq!((info.profile, info.rpus_in_access_unit), (8, 2));
        assert_eq!(av1_unit_rpu(&unit(&[hdr10plus_obu(400), shown()])), None);

        // an OBU cut short leaves the unit unread
        assert_eq!(av1_unit_rpu(&rpu[..rpu.len() - 1]), None);
        // an HDR10+ OBU that does not end in its trailing byte, and an RPU
        // the crate cannot read, are passed over
        let mut cut_hdr10plus = hdr10plus_obu(400);
        *cut_hdr10plus.last_mut().unwrap() = 0x01;
        let unreadable = metadata_obu(&rpu_t35(&[0x00, 0x01]));
        let info = av1_unit_rpu(&unit(&[cut_hdr10plus, unreadable.clone(), rpu, shown()]));
        assert_eq!(
            info,
            Some(RpuInfo {
                rpus_in_access_unit: 2,
                ..expected
            })
        );
        assert_eq!(av1_unit_rpu(&unit(&[unreadable, shown()])), None);
    }

    /// The synthetic AV1 source probes as Dolby Vision 10.1 in Matroska, by
    /// its record. Its IVF has no record, and a bare stream needs none. Both
    /// files have the first frame's RPU attached. Their first frame has
    /// HDR10+, an RPU and static HDR10 metadata. mkvmerge reads both
    #[test]
    fn the_synthetic_av1_source_probes_with_its_first_rpu_in_matroska_and_in_ivf() {
        let dir = tempfile::tempdir().unwrap();
        let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
        let expected_rpu = rpu_info(&source.rpus[0]).expect("the fixture's RPU reads");

        let p10_1 = DvProfile::P10 { compat_id: 1 };
        let probed_as = [
            (&source.matroska, StreamFormat::Matroska, p10_1),
            (&source.ivf, StreamFormat::Ivf, DvProfile::Other(10)),
        ];
        for (file, format, profile) in probed_as {
            let info = probed(file);
            let video = info.video(0).expect("a video track");
            assert_eq!(StreamFormat::of(&info.container), Some(format));
            assert_eq!(video.hdr, HdrFormat::DolbyVision(profile), "{format:?}");
            assert_eq!(video.rpu, Some(expected_rpu), "{format:?}");
            let first_frame = video.bitstream.as_ref().expect("the first frame was read");
            assert!(first_frame.hdr10plus && first_frame.dv_rpu, "{format:?}");
            let max_cll = video.hdr10.as_ref().and_then(|hdr10| hdr10.max_cll);
            assert_eq!(max_cll, Some(1000), "{format:?}");
            assert_eq!(video.mismatches(&info.container), [], "{format:?}");
            assert_eq!(info.container.mkvmerge_reads, Some(true), "{format:?}");
        }
    }
}
