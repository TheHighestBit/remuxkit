use std::time::Duration;

use muxkit::{BlockAdditionMapping, MappingEdits};

use crate::probe::{DvProfile, VideoTrack};
use crate::spec::{
    DolbyVision, DvTarget, Hdr10Plus, HdrMetadataFiles, VideoCodec, is_hlg, is_pq, is_wide_gamut,
    starting_rpu, transfer_is,
};

/// The BlockAddIDTypes of a Dolby Vision configuration record: up to
/// profile 7, profiles 8 to 10, and past them
const DVCC: u64 = u32::from_be_bytes(*b"dvcC") as u64;
pub(super) const DVVC: u64 = u32::from_be_bytes(*b"dvvC") as u64;
const DVWC: u64 = u32::from_be_bytes(*b"dvwC") as u64;

/// The BlockAddIDType of the enhancement layer's HEVC configuration record
pub(crate) const HVCE: u64 = u32::from_be_bytes(*b"hvcE") as u64;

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
    /// The record of RPUs of `rpu_profile` over `video`'s base layer, in a
    /// track of `codec`
    pub(crate) fn new(rpu_profile: u8, codec: VideoCodec, video: &VideoTrack) -> Record {
        let profile = record_profile(rpu_profile, codec);

        Record {
            profile,
            level: level(video),
            // mkvmerge sets it for the profiles that carry the layer
            enhancement: matches!(profile, 4 | 7),
            compatibility_id: compatibility_id(profile, rpu_profile, video),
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
            id_value: None,
            name: Some("Dolby Vision configuration".to_owned()),
            id_type: if self.profile > 7 { DVVC } else { DVCC },
            extra_data: self.bytes().to_vec(),
        }
    }
}

/// `record`, the data of a block addition mapping of `id_type`, as
/// mkvmerge writes a Dolby Vision record: the version, the profile, the
/// level, the three flags and the compatibility id, and zeros after them.
/// `None` for a mapping of another type, and for a record that is too
/// short to hold the id.
///
/// ffmpeg passes on the bits after the id as it reads them. An MPEG-TS
/// file's descriptor may hold ones there, which the record gives a
/// meaning that the descriptor did not
pub(crate) fn record_as_mkvmerge_writes_it(id_type: u64, record: &[u8]) -> Option<Vec<u8>> {
    if !matches!(id_type, DVCC | DVVC) || record.len() < 5 {
        return None;
    }

    let mut plain = vec![0; record.len()];
    plain[..4].copy_from_slice(&record[..4]);
    plain[4] = record[4] & 0xF0;

    Some(plain)
}

/// What a pass with `dolby_vision` and `hdr10plus` makes of `video`'s
/// block addition mappings. The pass writes a track of `codec`. `None`
/// when the profile of the RPUs it writes is unknown, which an RPU file
/// that was not read leaves
pub(crate) fn mapping_edits(
    dolby_vision: Option<&DolbyVision>,
    hdr10plus: Option<&Hdr10Plus>,
    video: &VideoTrack,
    codec: VideoCodec,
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
    let record = profile.map(|profile| Record::new(profile, codec, video));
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
/// counted in the encoded picture, whose width and height are given. The
/// encoded track is of `codec`. `None` when the profile of the RPUs is
/// unknown, which an RPU file that was not read leaves
pub(crate) fn carried_mappings(
    dolby_vision: Option<&DolbyVision>,
    video: &VideoTrack,
    codec: VideoCodec,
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
    let record = profile.map(|profile| Record::new(profile, codec, &encoded).mapping());

    Some(record.into_iter().collect())
}

/// The profile a record names for RPUs of `rpu_profile` in a track of
/// `codec`. An AV1 track's record says 10, whatever its RPUs say
fn record_profile(rpu_profile: u8, codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Hevc => rpu_profile,
        VideoCodec::Av1 => 10,
    }
}

/// The profile the record of a track of `codec` names over `video`'s base
/// layer, when the track's RPUs are of `rpu_profile`. An HEVC track's
/// record names `rpu_profile` itself, with the compatibility id it is given.
/// An AV1 track's names profile 10 with the id of `video`'s colour, as the
/// record a pass writes does (`written_record_profile`)
pub(crate) fn recorded_profile(
    rpu_profile: DvProfile,
    codec: VideoCodec,
    video: &VideoTrack,
) -> DvProfile {
    match codec {
        VideoCodec::Av1 => written_record_profile(rpu_profile.number(), codec, video),
        VideoCodec::Hevc => rpu_profile,
    }
}

/// The profile the record a pass writes names, over RPUs of `rpu_profile` on
/// `video`'s base layer in a track of `codec`. Its compatibility id comes
/// from `video`'s colour, in HEVC as in AV1. So it names the id that a
/// track without a record lacks
pub(crate) fn written_record_profile(
    rpu_profile: u8,
    codec: VideoCodec,
    video: &VideoTrack,
) -> DvProfile {
    let record = Record::new(rpu_profile, codec, video);

    DvProfile::of_record(record.profile, record.compatibility_id)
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

    rpu.map(|rpu| rpu.profile)
        .or(profile.map(DvProfile::number))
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

/// The frame rate of `video` as a numerator and a denominator: 24000 and
/// 1001 at 23.976 fps. `None` when the track declares no frame rate, or one
/// past 32 bits
pub(crate) fn frame_rate_fraction(video: &VideoTrack) -> Option<(u32, u32)> {
    let rate = video.frame_rate.filter(|r| r.num > 0 && r.den > 0)?;

    Some((u32::try_from(rate.num).ok()?, u32::try_from(rate.den).ok()?))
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

/// The base layer's compatibility id in a record of `profile`, as mkvmerge
/// derives it from the stream's colour. `rpu_profile` is the profile the
/// RPUs say. Profile 10 takes profile 8's ids. A profile 10 record over
/// RPUs of profile 5's kind has id 0. Their base layer is IPT, which plays
/// as nothing else
fn compatibility_id(profile: u8, rpu_profile: u8, video: &VideoTrack) -> u8 {
    match profile {
        4 | 9 => 2,
        7 => 6,
        10 if rpu_profile == 5 => 0,
        // an SDR base layer
        8 | 10 if !is_wide_gamut(video) => 2,
        8 | 10 if is_pq(video) => 1,
        // mkvmerge counts BT.2020's own 10-bit transfer as HLG
        8 | 10 if is_hlg(video) || transfer_is(video, 14, "bt2020-10") => 4,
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

    /// The record ffmpeg wrote of a transport stream's descriptor, and the
    /// one mkvmerge wrote of the same file: profile 8, level 10, with RPUs
    /// and a base layer, compatibility id 1 [measured]
    #[test]
    fn a_record_has_zeros_after_its_compatibility_id_as_mkvmerge_writes_it() {
        let mut of_ffmpeg = [0u8; 24];
        of_ffmpeg[..5].copy_from_slice(&[0x01, 0x00, 0x10, 0x55, 0x1C]);
        let mut of_mkvmerge = [0u8; 24];
        of_mkvmerge[..5].copy_from_slice(&[0x01, 0x00, 0x10, 0x55, 0x10]);

        for id_type in [DVCC, DVVC] {
            let plain = record_as_mkvmerge_writes_it(id_type, &of_ffmpeg);
            assert_eq!(plain.as_deref(), Some(&of_mkvmerge[..]));
            let same = record_as_mkvmerge_writes_it(id_type, &of_mkvmerge);
            assert_eq!(same.as_deref(), Some(&of_mkvmerge[..]));
        }
        // a mapping of another type is no record, and neither are bytes
        // that end ahead of the id
        assert_eq!(record_as_mkvmerge_writes_it(ITU_T_T35, &of_ffmpeg), None);
        assert_eq!(record_as_mkvmerge_writes_it(DVVC, &of_ffmpeg[..4]), None);
    }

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

    fn edits(dolby_vision: &DolbyVision, video: &VideoTrack, codec: VideoCodec) -> MappingEdits {
        let files = HdrMetadataFiles::new();
        mapping_edits(Some(dolby_vision), None, video, codec, &files).unwrap()
    }

    /// The record of RPUs of `rpu_profile` in an HEVC track
    fn hevc_record(rpu_profile: u8, video: &VideoTrack) -> Record {
        Record::new(rpu_profile, VideoCodec::Hevc, video)
    }

    #[test]
    fn the_records_are_the_ones_mkvmerge_wrote() {
        // mkvmerge v100 on the 161 MB clip at 8.1 and as MEL
        let clip = uhd(PQ);
        let mapping = hevc_record(8, &clip).mapping();
        assert_eq!(mapping.name.as_deref(), Some("Dolby Vision configuration"));
        assert_eq!(mapping.id_type, DVVC);
        assert_eq!(mapping.extra_data, record([1, 0, 0x10, 0x35, 0x10]));

        let mapping = hevc_record(7, &clip).mapping();
        assert_eq!(mapping.id_type, DVCC);
        assert_eq!(mapping.extra_data, record([1, 0, 0x0E, 0x37, 0x60]));
    }

    #[test]
    fn a_carried_track_gets_the_record_of_its_rpus_at_the_encodes_size() {
        let files = HdrMetadataFiles::new();
        let mappings = |dolby_vision: Option<&DolbyVision>, video: &VideoTrack, size| {
            carried_mappings(dolby_vision, video, VideoCodec::Hevc, size, &files).unwrap()
        };
        let mut source = uhd(PQ);
        source.rpu = Some(rpu(8));

        // the track's own RPUs, written as they are
        let own = mappings(None, &source, (3840, 2160));
        assert_eq!(own, [hevc_record(8, &source).mapping()]);
        // a smaller picture has a lower level
        let scaled = mappings(None, &source, (1920, 804));
        assert_eq!(
            scaled,
            [hevc_record(8, &picture(1920, 804, 41_708_333, PQ)).mapping()]
        );
        assert_ne!(scaled, own);

        // a profile 7 track converted on the way
        let p7 = uhd(PQ);
        let converted = mappings(Some(&target(DvTarget::Profile81)), &p7, (3840, 2160));
        assert_eq!(converted, [hevc_record(8, &p7).mapping()]);
        assert!(mappings(Some(&target(DvTarget::Removed)), &p7, (3840, 2160)).is_empty());

        // a track without RPUs gets no mapping
        source.rpu = None;
        assert!(mappings(None, &source, (3840, 2160)).is_empty());

        // an RPU file that was not read
        let from_file = DolbyVision {
            source: RpuSource::File(PathBuf::from("other.rpu.bin")),
            ..DolbyVision::default()
        };
        let unread = carried_mappings(
            Some(&from_file),
            &source,
            VideoCodec::Hevc,
            (3840, 2160),
            &files,
        );
        assert_eq!(unread, None);
    }

    #[test]
    fn an_av1_encode_gets_a_record_of_profile_10_with_or_without_an_intent() {
        let files = HdrMetadataFiles::new();
        let written = |dolby_vision: Option<&DolbyVision>, video: &VideoTrack| {
            let size = (video.width, video.height);
            let mappings =
                carried_mappings(dolby_vision, video, VideoCodec::Av1, size, &files).unwrap();
            assert!(mappings.iter().all(|mapping| mapping.id_type == DVVC));
            mappings
                .into_iter()
                .map(|mapping| mapping.extra_data)
                .collect::<Vec<_>>()
        };

        // a P8.1 track at 24 fps with nothing asked: 10.1 at level 6
        let mut p81 = picture(3840, 2160, 41_666_667, PQ);
        p81.rpu = Some(rpu(8));
        assert_eq!(written(None, &p81), [record([1, 0, 0x14, 0x35, 0x10])]);
        // the target's RPUs over an HLG picture: 10.4
        let mut p7_on_hlg = uhd(HLG);
        p7_on_hlg.rpu = Some(rpu(7));
        let to_84 = target(DvTarget::Profile84);
        assert_eq!(
            written(Some(&to_84), &p7_on_hlg),
            [record([1, 0, 0x14, 0x35, 0x40])]
        );
        // RPUs of profile 5's kind: 10.0
        let mut p5 = uhd(PQ);
        p5.rpu = Some(rpu(5));
        assert_eq!(written(None, &p5), [record([1, 0, 0x14, 0x35, 0x00])]);
        assert!(written(Some(&target(DvTarget::Removed)), &p81).is_empty());
    }

    #[test]
    fn the_compatibility_id_follows_the_picture() {
        let id = |profile, video: &VideoTrack| hevc_record(profile, video).compatibility_id;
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
    fn profile_10_takes_profile_8s_compatibility_ids_but_over_rpus_of_profile_5s_kind() {
        for colour in [PQ, HLG, [9, 9, 14], [9, 9, 1], SDR] {
            let video = uhd(colour);
            let of_profile_8 = compatibility_id(8, 8, &video);
            assert_eq!(compatibility_id(10, 8, &video), of_profile_8, "{colour:?}");
            assert_eq!(compatibility_id(10, 5, &video), 0, "{colour:?}");
        }
    }

    #[test]
    fn the_record_a_pass_writes_names_the_compatibility_id_a_track_without_one_lacks() {
        let (pq, hlg, sdr) = (uhd(PQ), uhd(HLG), uhd(SDR));
        let (hevc, av1) = (VideoCodec::Hevc, VideoCodec::Av1);

        let written = [
            (8, av1, &pq, DvProfile::P10 { compat_id: 1 }),
            (8, av1, &hlg, DvProfile::P10 { compat_id: 4 }),
            (5, av1, &pq, DvProfile::P10 { compat_id: 0 }),
            (8, hevc, &pq, DvProfile::P8 { compat_id: 1 }),
            (8, hevc, &hlg, DvProfile::P8 { compat_id: 4 }),
            (8, hevc, &sdr, DvProfile::P8 { compat_id: 2 }),
            (5, hevc, &pq, DvProfile::P5),
            (7, hevc, &pq, DvProfile::P7),
        ];
        for (rpus, codec, video, profile) in written {
            assert_eq!(written_record_profile(rpus, codec, video), profile);
        }
        // an HEVC record keeps the compatibility id it is given
        let given = DvProfile::P8 { compat_id: 1 };
        assert_eq!(recorded_profile(given, hevc, &hlg), given);
        assert_eq!(
            recorded_profile(given, av1, &hlg),
            DvProfile::P10 { compat_id: 4 }
        );
    }

    #[test]
    fn the_level_comes_from_the_frame_size_and_the_whole_frame_rate() {
        let level = |video: VideoTrack| hevc_record(8, &video).level;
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
    fn the_frame_rate_is_a_fraction_of_32_bit_parts() {
        let mut video = uhd(PQ);
        video.frame_rate = None;
        assert_eq!(frame_rate_fraction(&video), None);
        video.frame_rate = Some(Rational {
            num: 24000,
            den: 1001,
        });
        assert_eq!(frame_rate_fraction(&video), Some((24000, 1001)));
        // ffprobe's rate of a track without one
        video.frame_rate = Some(Rational { num: 0, den: 0 });
        assert_eq!(frame_rate_fraction(&video), None);
        video.frame_rate = Some(Rational {
            num: 1 << 32,
            den: 1,
        });
        assert_eq!(frame_rate_fraction(&video), None);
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

        let hevc = VideoCodec::Hevc;
        let (pq, hlg) = (uhd(PQ), uhd(HLG));
        let recorded = |profile, video| vec![hevc_record(profile, video).mapping()];
        assert_eq!(
            edits(&target(DvTarget::Profile81Mapped), &pq, hevc),
            without_layer(recorded(8, &pq))
        );
        // the id follows the picture, not the target's name
        let mapped_on_hlg = edits(&target(DvTarget::Profile81Mapped), &hlg, hevc);
        assert_eq!(mapped_on_hlg.add[0].extra_data[4] >> 4, 4);
        assert_eq!(
            edits(&target(DvTarget::Profile84), &hlg, hevc),
            without_layer(recorded(8, &hlg))
        );
        assert_eq!(
            edits(&target(DvTarget::Mel), &pq, hevc),
            with_layer(recorded(7, &pq))
        );
        assert_eq!(
            edits(&target(DvTarget::Removed), &pq, hevc),
            MappingEdits {
                max_block_addition_id: None,
                ..without_layer(Vec::new())
            }
        );

        let mut profile_5 = uhd(PQ);
        profile_5.rpu = Some(rpu(5));
        let kept = edits(&target(DvTarget::Keep), &profile_5, hevc);
        assert_eq!(kept, without_layer(recorded(5, &profile_5)));
        assert_eq!(kept.add[0].id_type, DVCC);

        // an AV1 track's record says 10 and carries no layer
        let in_av1 = edits(&target(DvTarget::Profile81Mapped), &pq, VideoCodec::Av1);
        assert_eq!(in_av1.remove, without_layer(Vec::new()).remove);
        assert_eq!(in_av1.add[0].extra_data, record([1, 0, 0x14, 0x35, 0x10]));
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
            let edits = mapping_edits(Some(&dolby_vision), None, video, VideoCodec::Hevc, files)?;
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
            VideoCodec::Hevc,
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
