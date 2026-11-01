use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use hevc_parser::HevcParser;
use hevc_parser::hevc::{
    NAL_AUD, NAL_PPS, NAL_SEI_PREFIX, NAL_SPS, NAL_UNSPEC62, NAL_UNSPEC63, NAL_VPS, NALUnit,
};
use hevc_parser::io::IoProcessor;

use super::bare_hevc::{self, Counted};
use super::matroska::Source;
use super::obu::{self, DynamicMetadata};
use super::{CHUNK, Nal, StreamFormat, T35, TemporalUnit, rpu_info, sps, t35};
use crate::probe::RpuInfo;
use crate::spec::VideoCodec;

/// How far into a bare stream the first access unit is looked for
const LIMIT: usize = 64 << 20;

/// The first RPU of the HEVC stream, out of its first access unit. Its
/// `el_units` says whether that unit holds NAL units of the enhancement
/// layer. Its `rpus_in_access_unit` counts the unit's RPUs. `None` when
/// there is no RPU, or the file cannot be read. `None` for an AV1 track
/// too. The probe reads the first unit of such a track once, for its RPU
/// through `av1_unit_rpu` and for what else the unit says
pub(crate) fn first_rpu(
    input: &Path,
    format: StreamFormat,
    codec: VideoCodec,
    track: Option<u64>,
) -> Option<RpuInfo> {
    match (codec, format) {
        (VideoCodec::Hevc, StreamFormat::Raw) => bare_hevc_start(input).rpu,
        (VideoCodec::Hevc, StreamFormat::Matroska) => matroska_hevc_rpu(input, track),
        // an IVF file holds AV1 alone
        (VideoCodec::Av1, _) | (VideoCodec::Hevc, StreamFormat::Ivf) => None,
    }
}

fn matroska_hevc_rpu(input: &Path, track: Option<u64>) -> Option<RpuInfo> {
    let mut source = Source::open(input, track).ok()?;
    let block = source.next().ok()??;
    let rpus = || (block.nals.iter().copied()).filter(|&nal| is_rpu(nal));
    let rpu = rpus().find_map(rpu_info)?;
    let el_units = block.nals.iter().copied().any(is_el_unit);
    let rpus = rpus().count();

    Some(RpuInfo {
        el_units,
        rpus_in_access_unit: u8::try_from(rpus).unwrap_or(u8::MAX),
        ..rpu
    })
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
    nal.first().is_some_and(|b| b >> 1 == NAL_UNSPEC62)
}

/// Whether `nal` is a unit of the enhancement layer, wrapped in NAL type 63
fn is_el_unit(nal: Nal) -> bool {
    nal.first().is_some_and(|b| b >> 1 == NAL_UNSPEC63)
}

/// What the probe reads of the first access unit of a bare HEVC stream
#[derive(Debug, Default, PartialEq)]
pub(crate) struct BareHevcStart {
    /// The first RPU, as `first_rpu` gives it
    pub(crate) rpu: Option<RpuInfo>,
    /// Nanoseconds a frame lasts by the first SPS's timing
    pub(crate) frame_duration: Option<u64>,
}

/// The first RPU and the frame duration of the bare HEVC stream `input`.
/// Each is `None` when the stream does not give it, or cannot be read
pub(crate) fn bare_hevc_start(input: &Path) -> BareHevcStart {
    let Ok(file) = File::open(input) else {
        return BareHevcStart::default();
    };
    let mut reader = Counted::new(BufReader::with_capacity(CHUNK, file));
    let mut finder = Finder {
        input: input.to_owned(),
        slices: 0,
        bytes: 0,
        rpu: None,
        el_units: false,
        rpus: 0,
        frame_duration: None,
        sps_seen: false,
    };
    // the finder stops the read with an error at the end of the first
    // access unit
    let _ = bare_hevc::split(&mut reader, &mut finder, false);
    let (el_units, rpus) = (finder.el_units, finder.rpus);

    BareHevcStart {
        rpu: finder.rpu.map(|rpu| RpuInfo {
            el_units,
            rpus_in_access_unit: rpus,
            ..rpu
        }),
        frame_duration: finder.frame_duration,
    }
}

/// Reads the first access unit of a bare stream for its RPU, its
/// enhancement layer's NAL units and its first SPS's timing. It stops at
/// the end of that access unit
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
    /// Nanoseconds a frame lasts by the first SPS
    frame_duration: Option<u64>,
    sps_seen: bool,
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
                NAL_SPS if !self.sps_seen => {
                    self.sps_seen = true;
                    self.frame_duration = sps::frame_duration_nanos(data);
                }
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
    use super::*;
    use crate::probe::{DvProfile, Enhancement, HdrFormat};
    use crate::testing::av1::{DynamicHdrAv1Source, hdr10plus_obu, rpu_obu};
    use crate::testing::{self, annex_b, matroska_hevc, probed, rpu_nal};

    const HEVC: VideoCodec = VideoCodec::Hevc;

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
        let info = first_rpu(&with, StreamFormat::Raw, HEVC, None).unwrap();
        assert_eq!(
            (info.profile, info.enhancement, info.el_units),
            (7, Some(Enhancement::Fel), true)
        );

        // the EL's units count anywhere in the first access unit, and only
        // there
        let el_units = |name, nals: &[Nal]| {
            let path = write(name, &annex_b(nals));
            first_rpu(&path, StreamFormat::Raw, HEVC, None).map(|info| info.el_units)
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
        assert_eq!(first_rpu(&late, StreamFormat::Raw, HEVC, None), None);
        let plain = write("plain.hevc", &annex_b(&[IDR, TRAIL, TRAIL]));
        assert_eq!(first_rpu(&plain, StreamFormat::Raw, HEVC, None), None);
        assert_eq!(
            first_rpu(&write("empty.hevc", b""), StreamFormat::Raw, HEVC, None),
            None
        );
        assert_eq!(
            first_rpu(&dir.path().join("none.hevc"), StreamFormat::Raw, HEVC, None),
            None
        );
        // a start code with no NAL behind it: no panic, no RPU
        let empty_unit = write("empty-unit.hevc", &annex_b(&[&[], IDR, &rpu]));
        assert_eq!(first_rpu(&empty_unit, StreamFormat::Raw, HEVC, None), None);
        assert_eq!(first_rpu(&plain, StreamFormat::Matroska, HEVC, None), None);
    }

    #[test]
    fn a_bare_streams_frame_duration_is_its_first_sps_timing() {
        let dir = tempfile::tempdir().unwrap();
        let stream = dir.path().join("in.hevc");
        testing::hevc_source(&testing::ffmpeg(), &[], &["-f", "hevc"], &stream);
        // 1001/24000 s, in whole nanoseconds
        let start = bare_hevc_start(&stream);
        assert_eq!(
            start,
            BareHevcStart {
                rpu: None,
                frame_duration: Some(41_708_333)
            }
        );

        let probe = probed(&stream);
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
        let profile =
            |track| first_rpu(&path, StreamFormat::Matroska, HEVC, track).map(|r| r.profile);
        assert_eq!(profile(Some(1)), Some(7));
        assert_eq!(profile(None), Some(7));
        assert_eq!(profile(Some(2)), None);

        // the EL's units count anywhere in the first block, and only there
        let el_units = |blocks: &[&[Nal]]| {
            std::fs::write(&path, matroska_hevc(&[], blocks)).unwrap();
            first_rpu(&path, StreamFormat::Matroska, HEVC, None).map(|info| info.el_units)
        };
        assert_eq!(el_units(&[&[IDR, &rpu, EL], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, EL, &rpu], &[TRAIL]]), Some(true));
        assert_eq!(el_units(&[&[IDR, &rpu], &[TRAIL, EL]]), Some(false));

        // the search ends with the first block
        std::fs::write(&path, matroska_hevc(&[], &[&[IDR], &[TRAIL, &rpu]])).unwrap();
        assert_eq!(profile(None), None);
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
