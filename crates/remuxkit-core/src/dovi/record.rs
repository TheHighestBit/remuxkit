use std::time::Duration;

use crate::matroska::{BlockAdditionMapping, MappingEdits};
use crate::probe::{DvProfile, VideoTrack};
use crate::spec::{
    DolbyVision, DvTarget, Hdr10Plus, HdrMetadataFiles, is_hlg, is_pq, is_wide_gamut, starting_rpu,
    transfer_is,
};

/// The BlockAddIDTypes of a Dolby Vision configuration record: up to
/// profile 7, profiles 8 to 10, and past them
const DVCC: u64 = u32::from_be_bytes(*b"dvcC") as u64;
const DVVC: u64 = u32::from_be_bytes(*b"dvvC") as u64;
const DVWC: u64 = u32::from_be_bytes(*b"dvwC") as u64;

/// The BlockAddIDType of the enhancement layer's HEVC configuration record
const HVCE: u64 = u32::from_be_bytes(*b"hvcE") as u64;

/// The BlockAddIDType of ITU-T T.35 metadata, which HDR10+ is
const ITU_T_T35: u64 = 4;

/// A Dolby Vision decoder configuration record
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Record {
    profile: u8,
    level: u8,
    /// The enhancement layer is present
    enhancement: bool,
    compatibility_id: u8,
}

impl Record {
    /// The record of RPUs of `profile` over `video`'s base layer
    pub(crate) fn new(profile: u8, video: &VideoTrack) -> Record {
        Record {
            profile,
            level: level(video),
            // mkvmerge sets it for the profiles that carry the layer
            enhancement: matches!(profile, 4 | 7),
            compatibility_id: compatibility_id(profile, video),
        }
    }

    /// Version 1.0, then 7 bits of profile, 6 of level, the RPU, EL and BL
    /// flags, 4 bits of compatibility id and zeros
    fn bytes(&self) -> [u8; 24] {
        let flags = 0b101 | u16::from(self.enhancement) << 1;
        let fields = u16::from(self.profile) << 9 | u16::from(self.level) << 3 | flags;
        let mut out = [0; 24];
        out[0] = 1;
        out[2..4].copy_from_slice(&fields.to_be_bytes());
        out[4] = self.compatibility_id << 4;
        out
    }

    /// The mapping mkvmerge writes it in
    pub(crate) fn mapping(&self) -> BlockAdditionMapping {
        BlockAdditionMapping {
            name: Some("Dolby Vision configuration".to_owned()),
            id_type: if self.profile > 7 { DVVC } else { DVCC },
            extra_data: self.bytes().to_vec(),
        }
    }
}

/// What a pass with `dolby_vision` and `hdr10plus` makes of `video`'s
/// block addition mappings. `None` when the profile of the RPUs it writes
/// is unknown, which an RPU file that was not read leaves
pub(crate) fn mapping_edits(
    dolby_vision: Option<&DolbyVision>,
    hdr10plus: Option<&Hdr10Plus>,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> Option<MappingEdits> {
    let mut edits = MappingEdits::default();
    // HDR10+ in block additions, dropped or replaced by the file's
    if hdr10plus.is_some() {
        edits.remove.push(ITU_T_T35);
    }
    let Some(dolby_vision) = dolby_vision else {
        return Some(edits);
    };

    edits.remove.extend([DVCC, DVVC, DVWC]);
    let profile = target_profile(dolby_vision, video, files)?;
    let record = profile.map(|profile| Record::new(profile, video));
    if !record.is_some_and(|record| record.enhancement) {
        edits.remove.push(HVCE);
    }
    if let Some(record) = record {
        edits.add.push(record.mapping());
        edits.max_block_addition_id = Some(1);
    }

    Some(edits)
}

/// The block addition mappings of the track that a carry of `video`
/// writes. The track gets the Dolby Vision record of the RPUs the carry
/// writes, and no mapping when it writes none. The record's level is
/// counted in the encoded picture, whose width and height are given.
/// `None` when the profile of the RPUs is unknown, which an RPU file that
/// was not read leaves
pub(crate) fn carried_mappings(
    dolby_vision: Option<&DolbyVision>,
    video: &VideoTrack,
    (width, height): (u32, u32),
    files: &HdrMetadataFiles,
) -> Option<Vec<BlockAdditionMapping>> {
    let profile = match dolby_vision {
        Some(dolby_vision) => target_profile(dolby_vision, video, files)?,
        None => video.rpu.map(|rpu| rpu.profile),
    };
    let encoded = VideoTrack {
        width,
        height,
        ..video.clone()
    };
    let record = profile.map(|profile| Record::new(profile, &encoded).mapping());

    Some(record.into_iter().collect())
}

/// The profile of the RPUs a pass with `dolby_vision` writes into
/// `video`. `Some(None)` when it writes none. `None` when the profile is
/// unknown, which an RPU file that was not read leaves
fn target_profile(
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> Option<Option<u8>> {
    Some(match dolby_vision.target {
        DvTarget::Keep => Some(written_profile(dolby_vision, video, files)?),
        DvTarget::Mel => Some(7),
        DvTarget::Profile81 | DvTarget::Profile81Mapped | DvTarget::Profile84 => Some(8),
        DvTarget::Removed => None,
    })
}

/// The profile of the RPUs `Keep` writes.
fn written_profile(
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> Option<u8> {
    let (rpu, profile) = starting_rpu(dolby_vision, video, files);
    let number = |profile| match profile {
        DvProfile::P5 => 5,
        DvProfile::P7 => 7,
        DvProfile::P8 { .. } => 8,
        DvProfile::Other(number) => number,
    };

    rpu.map(|rpu| rpu.profile).or(profile.map(number))
}

/// The pixels per second at the frame rate truncated to a whole number.
/// 0 past the table and without a frame rate.
fn level(video: &VideoTrack) -> u8 {
    /// The most pixels per second of each level from 1
    const LIMITS: [u64; 13] = [
        22_118_400,
        27_648_000,
        49_766_400,
        62_208_000,
        124_416_000,
        199_065_600,
        248_832_000,
        398_131_200,
        497_664_000,
        995_328_000,
        995_328_000,
        1_990_656_000,
        3_981_312_000,
    ];
    let Some(duration) = frame_duration(video).filter(|d| !d.is_zero()) else {
        return 0;
    };
    let rate = 1_000_000_000 / duration.as_nanos() as u64;
    let pixels = rate * u64::from(video.width) * u64::from(video.height);

    match LIMITS.iter().position(|limit| pixels <= *limit) {
        // levels 10 and 11 share a limit, 11 for a picture wider than 3840
        Some(9) if video.width > 3840 => 11,
        Some(below) => below as u8 + 1,
        None => 0,
    }
}

/// The nanoseconds one frame of `video` lasts, as `frame_duration` gives
/// them
pub(crate) fn frame_nanos(video: &VideoTrack) -> Option<u64> {
    frame_duration(video).and_then(|duration| u64::try_from(duration.as_nanos()).ok())
}

/// The track's DefaultDuration, or else its frame rate's
pub(crate) fn frame_duration(video: &VideoTrack) -> Option<Duration> {
    let header = video.header.as_ref().and_then(|h| h.default_duration);
    if let Some(nanoseconds) = header {
        return Some(Duration::from_nanos(nanoseconds));
    }

    let rate = video.frame_rate.filter(|r| r.num > 0 && r.den > 0)?;
    let nanoseconds = 1_000_000_000 * rate.den as u64 / rate.num as u64;
    Some(Duration::from_nanos(nanoseconds))
}

/// The base layer's compatibility id, as mkvmerge derives it from the
/// profile and the stream's colour
fn compatibility_id(profile: u8, video: &VideoTrack) -> u8 {
    match profile {
        4 | 9 => 2,
        7 => 6,
        // an SDR base layer
        8 if !is_wide_gamut(video) => 2,
        8 if is_pq(video) => 1,
        // mkvmerge counts BT.2020's own 10-bit transfer as HLG
        8 if is_hlg(video) || transfer_is(video, 14, "bt2020-10") => 4,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::probe::{HdrMetadataFile, Rational, RpuInfo, Track, TrackHeader};
    use crate::spec::RpuSource;
    use crate::testing::dolby_vision_7;

    /// ISO/IEC 23091-2 codes: BT.2020 primaries and matrix, PQ
    const PQ: [u64; 3] = [9, 9, 16];
    const HLG: [u64; 3] = [9, 9, 18];
    const SDR: [u64; 3] = [1, 1, 1];

    /// A picture of `width` × `height`, a frame each `duration` ns, whose
    /// header gives the primaries, matrix and transfer of `colour`
    fn picture(width: u32, height: u32, duration: u64, colour: [u64; 3]) -> VideoTrack {
        let Track::Video(mut video) = dolby_vision_7(0) else {
            unreachable!("a video track");
        };
        video.width = width;
        video.height = height;
        video.header = Some(TrackHeader {
            default_duration: Some(duration),
            color_primaries: Some(colour[0]),
            color_matrix_coefficients: Some(colour[1]),
            color_transfer_characteristics: Some(colour[2]),
            ..TrackHeader::default()
        });
        *video
    }

    /// 3840 × 2160 at 23.976
    fn uhd(colour: [u64; 3]) -> VideoTrack {
        picture(3840, 2160, 41_708_333, colour)
    }

    fn record(bytes: [u8; 5]) -> Vec<u8> {
        [&bytes[..], &[0; 19]].concat()
    }

    fn target(target: DvTarget) -> DolbyVision {
        DolbyVision {
            target,
            ..DolbyVision::default()
        }
    }

    fn rpu(profile: u8) -> RpuInfo {
        RpuInfo {
            profile,
            enhancement: None,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: false,
            el_units: false,
            rpus_in_access_unit: 1,
        }
    }

    fn edits(dolby_vision: &DolbyVision, video: &VideoTrack) -> MappingEdits {
        mapping_edits(Some(dolby_vision), None, video, &HdrMetadataFiles::new()).unwrap()
    }

    #[test]
    fn the_records_are_the_ones_mkvmerge_wrote() {
        // mkvmerge v100 on the 161 MB clip at 8.1 and as MEL
        let clip = uhd(PQ);
        let mapping = Record::new(8, &clip).mapping();
        assert_eq!(mapping.name.as_deref(), Some("Dolby Vision configuration"));
        assert_eq!(mapping.id_type, DVVC);
        assert_eq!(mapping.extra_data, record([1, 0, 0x10, 0x35, 0x10]));

        let mapping = Record::new(7, &clip).mapping();
        assert_eq!(mapping.id_type, DVCC);
        assert_eq!(mapping.extra_data, record([1, 0, 0x0E, 0x37, 0x60]));
    }

    #[test]
    fn a_carried_track_gets_the_record_of_its_rpus_at_the_encodes_size() {
        let files = HdrMetadataFiles::new();
        let mappings = |dolby_vision: Option<&DolbyVision>, video: &VideoTrack, size| {
            carried_mappings(dolby_vision, video, size, &files).unwrap()
        };
        let mut source = uhd(PQ);
        source.rpu = Some(rpu(8));

        // the track's own RPUs, written as they are
        let own = mappings(None, &source, (3840, 2160));
        assert_eq!(own, [Record::new(8, &source).mapping()]);
        // a smaller picture has a lower level
        let scaled = mappings(None, &source, (1920, 804));
        assert_eq!(
            scaled,
            [Record::new(8, &picture(1920, 804, 41_708_333, PQ)).mapping()]
        );
        assert_ne!(scaled, own);

        // a profile 7 track converted on the way
        let p7 = uhd(PQ);
        let converted = mappings(Some(&target(DvTarget::Profile81)), &p7, (3840, 2160));
        assert_eq!(converted, [Record::new(8, &p7).mapping()]);
        assert!(mappings(Some(&target(DvTarget::Removed)), &p7, (3840, 2160)).is_empty());

        // a track without RPUs gets no mapping
        source.rpu = None;
        assert!(mappings(None, &source, (3840, 2160)).is_empty());

        // an RPU file that was not read
        let from_file = DolbyVision {
            source: RpuSource::File(PathBuf::from("other.rpu.bin")),
            ..DolbyVision::default()
        };
        assert_eq!(
            carried_mappings(Some(&from_file), &source, (3840, 2160), &files),
            None
        );
    }

    #[test]
    fn the_compatibility_id_follows_the_picture() {
        let id = |profile, video: &VideoTrack| Record::new(profile, video).compatibility_id;
        assert_eq!(id(8, &uhd(PQ)), 1);
        assert_eq!(id(8, &uhd(HLG)), 4);
        assert_eq!(id(8, &uhd([9, 9, 14])), 4, "BT.2020's 10-bit transfer");
        assert_eq!(id(8, &uhd([9, 9, 1])), 0);
        assert_eq!(id(8, &uhd(SDR)), 2);
        assert_eq!(id(7, &uhd(SDR)), 6);
        assert_eq!(id(5, &uhd(PQ)), 0);

        // the names the stream declares serve as well
        let mut named = uhd(PQ);
        named.header = None;
        named.color.primaries = Some("bt2020".to_owned());
        named.color.matrix = Some("bt2020nc".to_owned());
        named.color.transfer = Some("arib-std-b67".to_owned());
        assert_eq!(id(8, &named), 4);
    }

    #[test]
    fn the_level_comes_from_the_frame_size_and_the_whole_frame_rate() {
        let level = |video: VideoTrack| Record::new(8, &video).level;
        assert_eq!(level(picture(1920, 1080, 41_666_667, PQ)), 3);
        assert_eq!(level(uhd(PQ)), 6);
        // a remux mkvmerge v92 wrote says 10
        assert_eq!(level(picture(3840, 2076, 41_708_333, PQ)), 6);
        assert_eq!(level(picture(3840, 2160, 40_000_000, PQ)), 7);
        assert_eq!(level(picture(4096, 2160, 16_666_667, PQ)), 11);

        let mut rated = uhd(PQ);
        rated.header = None;
        assert_eq!(level(rated.clone()), 0, "without a frame rate");
        rated.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        assert_eq!(level(rated), 6);
    }

    #[test]
    fn a_conversion_replaces_the_dolby_vision_mapping() {
        let dolby_vision = [DVCC, DVVC, DVWC];
        let with_layer = |add: Vec<BlockAdditionMapping>| MappingEdits {
            remove: dolby_vision.to_vec(),
            add,
            max_block_addition_id: Some(1),
        };
        let without_layer = |add: Vec<BlockAdditionMapping>| MappingEdits {
            remove: [&dolby_vision[..], &[HVCE]].concat(),
            ..with_layer(add)
        };

        let (pq, hlg) = (uhd(PQ), uhd(HLG));
        let record = |profile, video| vec![Record::new(profile, video).mapping()];
        assert_eq!(
            edits(&target(DvTarget::Profile81Mapped), &pq),
            without_layer(record(8, &pq))
        );
        // the id follows the picture, not the target's name
        let mapped_on_hlg = edits(&target(DvTarget::Profile81Mapped), &hlg);
        assert_eq!(mapped_on_hlg.add[0].extra_data[4] >> 4, 4);
        assert_eq!(
            edits(&target(DvTarget::Profile84), &hlg),
            without_layer(record(8, &hlg))
        );
        assert_eq!(
            edits(&target(DvTarget::Mel), &pq),
            with_layer(record(7, &pq))
        );
        assert_eq!(
            edits(&target(DvTarget::Removed), &pq),
            MappingEdits {
                max_block_addition_id: None,
                ..without_layer(Vec::new())
            }
        );

        let mut profile_5 = uhd(PQ);
        profile_5.rpu = Some(rpu(5));
        let kept = edits(&target(DvTarget::Keep), &profile_5);
        assert_eq!(kept, without_layer(record(5, &profile_5)));
        assert_eq!(kept.add[0].id_type, DVCC);
    }

    #[test]
    fn an_rpu_file_kept_as_it_is_gets_a_record_of_its_profile() {
        let path = PathBuf::from("in.bin");
        let file = HdrMetadataFile::Rpu {
            count: 2,
            first: rpu(8),
        };
        let files = HdrMetadataFiles::from([(path.clone(), Ok(file))]);
        let dolby_vision = DolbyVision {
            source: RpuSource::File(path),
            ..target(DvTarget::Keep)
        };
        let written = |video: &VideoTrack, files: &HdrMetadataFiles| {
            let edits = mapping_edits(Some(&dolby_vision), None, video, files)?;
            Some(edits.add[0].extra_data[..5].to_vec())
        };

        let mut hdr10 = picture(1920, 1080, 41_666_667, PQ);
        hdr10.rpu = None;
        assert_eq!(written(&hdr10, &files), Some(vec![1, 0, 0x10, 0x1D, 0x10]));
        hdr10 = picture(3840, 2160, 41_708_333, PQ);
        hdr10.rpu = None;
        assert_eq!(written(&hdr10, &files), Some(vec![1, 0, 0x10, 0x35, 0x10]));
        // a file that was not read gives no profile
        assert_eq!(written(&hdr10, &HdrMetadataFiles::new()), None);
    }

    #[test]
    fn a_pass_on_hdr10plus_alone_keeps_the_dolby_vision_mapping() {
        let edits = mapping_edits(
            None,
            Some(&Hdr10Plus::Drop),
            &uhd(PQ),
            &HdrMetadataFiles::new(),
        );
        assert_eq!(
            edits,
            Some(MappingEdits {
                remove: vec![ITU_T_T35],
                ..MappingEdits::default()
            })
        );
    }
}
