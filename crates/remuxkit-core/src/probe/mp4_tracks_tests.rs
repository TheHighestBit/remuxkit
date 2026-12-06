use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::generate::GenerateConfig;
use mp4ameta::{Img, ImgFmt, Tag};

use std::io::Cursor;
use std::path::Path;

use super::mp4_tracks::{read_tracks_from, stream_track_id, track_name};
use super::{
    DvProfile, Enhancement, FfprobeValue, HdrFormat, MediaInfo, Mp4Answer, Mp4Facts, Mp4Feature,
    Mp4Refusal, ProjectionPose, Track, TrackCommon, TrackHeader, Uncarried,
};
use crate::changes::{Change, TransformChange, changes};
use crate::dovi::{
    AMF_SPS, Nal, Obu, Unit, av1c, scalable_shown, static_hdr10_nals, static_hdr10_obus, unit,
};
use crate::fel::compose_track_tests::{DualLayerSource, FRAMES};
use crate::mp4::{CarryEditRefusal, EditRefusal, EntryRefusal, FourCc, Refusal};
use crate::ops::TrackRefusal;
use crate::ops::encode::frames_ffmpeg_reads;
use crate::spec::{
    DolbyVision, DvTarget, Intents, RemuxSpec, SpecError, TrackRef, TrackTransform, VideoIntents,
    derived_baseline,
};
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::av1::{DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, rpu_obu};
use crate::testing::{
    self, Mp4Edit, Mp4File, Mp4Sample, Mp4Track, esds, ffmpeg_to_file, hevc_frame, hvcc, mp4_box,
    mp4_full_box, plan_context, probed, rpu_nal, sample_entry, sound_entry, timed_text_entry,
    timed_text_sample, visual_entry, x265_encode,
};
use crate::warnings::{Warning, warnings};

pub(super) const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10];
const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
/// A unit of the enhancement layer, wrapped in NAL type 63
const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];

/// The sequence header OBU SVT-AV1 writes for a 64 by 48 picture of 10
/// bits in BT.2020 and PQ
pub(super) const SEQUENCE_HEADER: Obu = &[
    0x0A, 0x0E, 0x02, 0x00, 0x00, 0x05, 0x55, 0x7F, 0xBC, 0x6A, 0xF9, 0x50, 0x20, 0x20, 0x90, 0x40,
];

/// A `tkhd` matrix that turns the picture a quarter
const QUARTER_TURN: [i32; 9] = [0, -0x1_0000, 0, 0x1_0000, 0, 0, 0, 0, 0x4000_0000];

/// The track whose number, its `tkhd` track_ID, is `number`
pub(super) fn numbered(info: &MediaInfo, number: u64) -> &Track {
    (info.tracks.iter())
        .find(|track| track.common().is_some_and(|c| c.number == Some(number)))
        .unwrap_or_else(|| panic!("no track {number}"))
}

pub(super) fn common(track: &Track) -> &TrackCommon {
    track.common().expect("a track of a kind")
}

pub(super) fn facts(track: &Track) -> Mp4Facts {
    common(track).mp4.expect("the reader's facts")
}

pub(super) fn refused(refusal: Mp4Refusal) -> Mp4Answer {
    Mp4Answer::Refused(refusal)
}

/// An AAC entry of 48 kHz stereo
pub(super) fn aac() -> Vec<u8> {
    sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&[0x11, 0x90]))])
}

/// An HEVC track keyed 1 of three frames of 40 ms: `first`, then two of
/// `TRAIL`. Its record holds `AMF_SPS` and the SEI of `P3_1000_HDR10`
pub(super) fn hevc_track(first: Unit) -> Mp4Track {
    let seis = static_hdr10_nals(P3_1000_HDR10);
    let sets: Vec<Nal> = [AMF_SPS]
        .into_iter()
        .chain(seis.iter().map(Vec::as_slice))
        .collect();
    let entry = visual_entry(b"hvc1", 64, 48, &[mp4_box(b"hvcC", &hvcc(&sets))]);
    let later = |nals| Mp4Sample {
        sync: false,
        ..Mp4Sample::new(&hevc_frame(nals), 40)
    };
    let samples = vec![
        Mp4Sample::new(&hevc_frame(first), 40),
        later(&[TRAIL]),
        later(&[TRAIL]),
    ];
    let mut video = Mp4Track::new(1, b"vide", entry, 1000, samples);
    (video.width, video.height) = (64, 48);

    video
}

/// An AV1 track keyed `track_id` of two units of 40 ms. Its av1C holds
/// `SEQUENCE_HEADER`. Its first unit holds an RPU, the static values of
/// `P3_1000_HDR10` and a frame of a scalable stream
fn scalable_av1_track(track_id: u32) -> Mp4Track {
    let av1c = av1c(2, &[SEQUENCE_HEADER.to_vec()]);
    let entry = visual_entry(b"av01", 64, 48, &[mp4_box(b"av1C", &av1c)]);
    let mut first = vec![rpu_obu("pianist")];
    first.extend(static_hdr10_obus(P3_1000_HDR10));
    first.push(scalable_shown());
    let later = Mp4Sample {
        sync: false,
        ..Mp4Sample::new(&unit(&[scalable_shown()]), 40)
    };
    let samples = vec![Mp4Sample::new(&unit(&first), 40), later];
    let mut av1 = Mp4Track::new(track_id, b"vide", entry, 1000, samples);
    (av1.width, av1.height) = (64, 48);

    av1
}

/// A file of six tracks, keyed 1, 3, 4, 5, 6 and 7 as the web releases
/// skip a key:
/// - HEVC of `hevc_track`, turned a quarter, named with padding, delayed
///   by an empty edit of 500 ms. Its first sample holds a profile 7 RPU
///   and EL units;
/// - `tx3g` of two cues and two empty samples;
/// - a sound entry no row of the table reads;
/// - AAC with two media edits;
/// - AAC whose `stts` times two of its three samples;
/// - AV1 of `scalable_av1_track`
fn built_file() -> Vec<u8> {
    let rpu = rpu_nal("transformers");
    let mut video = hevc_track(&[IDR, &rpu, EL]);
    video.edits = Some(vec![Mp4Edit::new(500, -1), Mp4Edit::new(120, 0)]);
    video.name = Some(b"  Main video\0".to_vec());
    video.matrix = QUARTER_TURN;

    let cues = [
        timed_text_sample("One", &[]),
        timed_text_sample("", &[]),
        timed_text_sample("Two", &[]),
        timed_text_sample("", &[]),
    ];
    let cues = cues.iter().map(|cue| Mp4Sample::new(cue, 30)).collect();
    let text = Mp4Track::new(3, b"sbtl", timed_text_entry(), 1000, cues);

    let unread_entry = sound_entry(b"abcd", 0, 2, 16, 48000, &[]);
    let sound = |n: u8| Mp4Sample::new(&[n; 8], 1024);
    let unread = Mp4Track::new(4, b"soun", unread_entry, 48000, vec![sound(0), sound(1)]);

    let mut edited = Mp4Track::new(5, b"soun", aac(), 48000, vec![sound(2), sound(3)]);
    edited.edits = Some(vec![Mp4Edit::new(20, 0), Mp4Edit::new(20, 1024)]);

    let mut untimed = Mp4Track::new(6, b"soun", aac(), 48000, (4..7).map(sound).collect());
    // two samples of 1024 ticks
    let stts = [&[0, 0, 0, 1][..], &[0, 0, 0, 2], &[0, 0, 4, 0]].concat();
    untimed.table_boxes = vec![mp4_full_box(b"stts", 0, 0, &stts)];

    let tracks = vec![video, text, unread, edited, untimed, scalable_av1_track(7)];

    Mp4File::new(tracks).bytes()
}

/// The probe of the MP4 file of `tracks`, written into `dir`
pub(super) fn probed_mp4(dir: &Path, tracks: Vec<Mp4Track>) -> MediaInfo {
    let path = dir.join("in.mp4");
    std::fs::write(&path, Mp4File::new(tracks).bytes()).unwrap();

    probed(&path)
}

/// The probe of `built_file`
fn probed_built_file() -> MediaInfo {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mp4");
    std::fs::write(&path, built_file()).unwrap();

    probed(&path)
}

/// The spec that keeps every track of `info` and encodes track 0, its
/// video, with x265
fn encoding_the_video(info: &MediaInfo) -> RemuxSpec {
    let mut spec = RemuxSpec::keeping_all(info, "in.mp4", "out.mkv");
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        }),
    });

    spec
}

#[test]
fn the_video_of_a_built_mp4_has_what_the_reader_reads_of_it() {
    let info = probed_built_file();
    assert_eq!(info.container.mp4_reader_failure, None);
    assert_eq!(info.tracks.len(), 6);

    let Track::Video(video) = numbered(&info, 1) else {
        panic!("track 1 is video")
    };
    let c = &video.common;
    assert_eq!(c.codec_id.as_deref(), Some("V_MPEGH/ISO/HEVC"));
    assert_eq!(
        (c.frames, c.title.as_deref()),
        (Some(3), Some("Main video"))
    );
    let pose = ProjectionPose {
        yaw: 0.0,
        roll: 90.0,
    };
    assert_eq!((video.pose, video.turned_by_container), (Some(pose), true));
    let rpu = video.rpu.expect("the first sample's RPU");
    assert_eq!(
        (rpu.profile, rpu.enhancement, rpu.el_units),
        (7, Some(Enhancement::Fel), true)
    );
    assert_eq!(video.hdr, HdrFormat::DolbyVision(DvProfile::P7));
    assert!(video.level.is_some(), "the record's SPS codes the level");
    let coded = video.coded.as_ref().expect("the coded headers");
    assert!(coded.hdr10.is_some(), "the record's SEI");

    let video_facts = c.mp4.unwrap();
    assert_eq!(video_facts.start_nanos, Some(500_000_000));
    assert_eq!(
        (video_facts.extraction, video_facts.pass, video_facts.bake),
        (Mp4Answer::Served, Mp4Answer::Served, Mp4Answer::Served)
    );
    let empty_edit = refused(Mp4Refusal::CarryEdit(CarryEditRefusal::EmptyEdit));
    assert_eq!(video_facts.carry, empty_edit);

    // a derived track is the encode's, which no MP4 holds
    let derived = derived_baseline(c);
    let answer = derived.mp4_answer(&info.container, Mp4Feature::Extraction);
    assert_eq!(answer, None);
}

/// mkvmerge drops the empty cues, and so do the frames
#[test]
fn a_tx3g_track_counts_its_cues_alone() {
    let info = probed_built_file();
    let text = numbered(&info, 3);
    assert_eq!(common(text).codec_id.as_deref(), Some("S_TEXT/UTF8"));
    assert_eq!(common(text).frames, Some(2));

    let text_facts = facts(text);
    assert_eq!(text_facts.extraction, Mp4Answer::Served);
    let not_video = refused(Mp4Refusal::NotHevcOrAv1);
    assert_eq!((text_facts.pass, text_facts.bake), (not_video, not_video));
}

#[test]
fn a_track_the_table_has_no_row_of_keeps_its_number_and_its_clock() {
    let info = probed_built_file();
    let unread = numbered(&info, 4);
    assert_eq!(
        (common(unread).codec_id.as_deref(), common(unread).frames),
        (None, Some(2))
    );

    let unknown = EntryRefusal::UnknownEntry(FourCc(*b"abcd"));
    assert_eq!(
        facts(unread).extraction,
        refused(Mp4Refusal::Entry(unknown))
    );
    assert_eq!(facts(unread).start_nanos, Some(0));
}

#[test]
fn a_refused_edit_list_leaves_a_track_without_a_clock() {
    let info = probed_built_file();
    let edited = numbered(&info, 5);
    assert_eq!(common(edited).frames, None);

    let several = Refusal::Edits(EditRefusal::SeveralMediaEdits(2));
    let edited_facts = facts(edited);
    assert_eq!(edited_facts.start_nanos, None);
    for feature in [Mp4Feature::Extraction, Mp4Feature::Pass, Mp4Feature::Carry] {
        assert_eq!(
            edited_facts.answer(feature),
            refused(Mp4Refusal::Track(several))
        );
    }
}

/// An MP4 video has the colour of its `colr` as mkvmerge writes it: no
/// value that leaves a field unspecified, and no range. It has the display
/// size of its `tkhd` where that differs from its picture's
#[test]
fn an_mp4_video_has_the_colour_and_the_display_size_mkvmerge_gives_it() {
    // BT.2020 primaries, PQ, an unspecified matrix, full range
    let colr = [&b"nclx"[..], &[0, 9, 0, 16, 0, 2, 0x80]].concat();
    let video = |track_id, (width, height)| {
        let mut video = hevc_track(&[IDR]);
        let boxes = [mp4_box(b"hvcC", &hvcc(&[AMF_SPS])), mp4_box(b"colr", &colr)];
        video.entries = vec![visual_entry(b"hvc1", 64, 48, &boxes)];
        (video.track_id, video.width, video.height) = (track_id, width, height);

        video
    };
    let dir = tempfile::tempdir().unwrap();
    let info = probed_mp4(dir.path(), vec![video(1, (96, 48)), video(2, (64, 48))]);

    let shown = |number| match numbered(&info, number) {
        Track::Video(video) => (video.header.clone(), video.display_size),
        _ => panic!("track {number} is video"),
    };
    let header = TrackHeader {
        color_primaries: Some(9),
        color_transfer_characteristics: Some(16),
        ..TrackHeader::default()
    };
    assert_eq!(shown(1), (Some(header.clone()), Some((96, 48))));
    assert_eq!(shown(2), (Some(header), None));
}

/// A track whose `tkhd` lacks the enabled mark is not enabled
#[test]
fn the_enabled_mark_of_tkhd_is_read() {
    let sound = |track_id, flags| {
        let samples = (0..2).map(|_| Mp4Sample::new(&[0; 8], 1024)).collect();
        let mut track = Mp4Track::new(track_id, b"soun", aac(), 48000, samples);
        track.flags = flags;

        track
    };
    let dir = tempfile::tempdir().unwrap();
    // enabled and in the movie, then in the movie alone
    let info = probed_mp4(dir.path(), vec![sound(1, 0x3), sound(2, 0x2)]);

    assert!(facts(numbered(&info, 1)).enabled);
    assert!(!facts(numbered(&info, 2)).enabled);
}

/// The reader takes the samples the three tables agree on
#[test]
fn a_track_whose_tables_disagree_takes_the_samples_they_agree_on() {
    let info = probed_built_file();
    let untimed = numbered(&info, 6);
    assert_eq!(common(untimed).frames, Some(2));

    let counts = facts(untimed).table_mismatch.expect("the tables disagree");
    assert_eq!((counts.sized, counts.timed, counts.chunked), (3, 2, 3));
}

/// A remux writes no track whose tables disagree. A job that keeps one is
/// refused before it starts, and names the track and the counts
#[test]
fn a_kept_track_whose_tables_disagree_refuses_the_job() {
    let info = probed_built_file();
    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");

    let errors = spec.validate(&plan_context(&info)).unwrap_err();
    let counts = facts(numbered(&info, 6)).table_mismatch.unwrap();
    let refused = SpecError::TrackRefused {
        track: TrackRef::input(4),
        refusal: TrackRefusal::Mp4(Mp4Refusal::TablesDisagree(counts)),
    };
    assert!(errors.contains(&refused), "{errors:?}");
}

/// ffmpeg's encode keeps the samples past a track's durations, each with
/// the last duration. The reader leaves them out. So the carry would find
/// encoded frames without a source frame, and the encode's frames are not
/// counted
#[test]
fn a_video_whose_durations_run_short_is_refused_for_the_carry() {
    let dir = tempfile::tempdir().unwrap();
    let mut video = hevc_track(&[IDR]);
    // two samples of 40 ticks
    let stts = [&[0, 0, 0, 1][..], &[0, 0, 0, 2], &[0, 0, 0, 40]].concat();
    video.table_boxes = vec![mp4_full_box(b"stts", 0, 0, &stts)];
    let info = probed_mp4(dir.path(), vec![video]);

    let video = numbered(&info, 1);
    let counts = facts(video).table_mismatch.expect("the tables disagree");
    assert!(counts.durations_run_short());
    assert_eq!(facts(video).pass, Mp4Answer::Served);
    let fewer = refused(Mp4Refusal::FewerDurations(counts));
    assert_eq!(facts(video).carry, fewer);
    assert_eq!(frames_ffmpeg_reads(common(video), &info.container), None);
}

/// The pass reads no unit of a scalable AV1 stream, and validate says so
/// before it names the container
#[test]
fn a_scalable_av1_track_of_an_mp4_is_refused_its_metadata_for_its_layers() {
    let info = probed_built_file();
    let Track::Video(video) = numbered(&info, 7) else {
        panic!("track 7 is video")
    };
    assert_eq!(video.common.codec_id.as_deref(), Some("V_AV1"));
    assert!(video.rpu.is_some(), "the first unit's RPU");
    assert!(video.av1_in_band.is_some() && video.av1_scalable);
    assert!(video.level.is_some(), "the av1C's sequence header");
    let facts = video.common.mp4.unwrap();
    assert_eq!(facts.pass, Mp4Answer::Served);
    assert_eq!(facts.bake, refused(Mp4Refusal::NoEnhancementLayer));

    let track = TrackRef::input(video.common.index.into());
    let mut spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");
    spec.select_tracks(&[track]).unwrap();
    spec.transforms.push(TrackTransform {
        track,
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    });
    let errors = spec.validate(&plan_context(&info)).err();
    assert_eq!(errors, Some(vec![SpecError::ScalableAv1 { track }]));
}

/// ffmpeg turns a picture by its display matrix's rotation, each column's
/// scale left out. mkvmerge writes no pose of a turn whose columns differ
/// in scale. A translation turns nothing
#[test]
fn an_encode_refuses_a_picture_ffmpeg_turns_whatever_its_matrix_scales() {
    let dir = tempfile::tempdir().unwrap();
    let probed_with = |matrix| {
        let mut video = hevc_track(&[IDR]);
        video.matrix = matrix;
        probed_mp4(dir.path(), vec![video])
    };
    let refuses_turned = |info: &MediaInfo| {
        let errors = encoding_the_video(info).validate(&plan_context(info)).err();
        let turned = SpecError::EncodeTurnedPicture {
            track: TrackRef::input(0),
        };
        errors.unwrap_or_default().contains(&turned)
    };

    let scaled_turn = probed_with([0, -0x2_0000, 0, 0x1_0000, 0, 0, 0, 0, 0x4000_0000]);
    let video = scaled_turn.video(0).unwrap();
    assert_eq!((video.turned_by_container, video.pose), (true, None));
    assert!(refuses_turned(&scaled_turn));

    let shifted = probed_with([0x1_0000, 0, 0, 0, 0x1_0000, 0, 0x14_0000, 0, 0x4000_0000]);
    let video = shifted.video(0).unwrap();
    assert_eq!((video.turned_by_container, video.pose), (false, None));
    assert!(!refuses_turned(&shifted));
}

/// A cover is no track, and stays with the covers
#[test]
fn each_stream_ties_to_its_track_by_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let sine = ["-f", "lavfi", "-i", "sine=duration=0.2", "-c:a", "aac"];
    let titled = ["-metadata:s:a:0", "title=Commentary"];
    let path = ffmpeg_to_file(dir.path(), "in.mp4", &[&sine[..], &titled].concat());
    let mut tag = Tag::read_from_path(&path).unwrap();
    tag.add_artwork(Img::new(ImgFmt::Jpeg, vec![2; 30]));
    tag.write_to_path(&path).unwrap();

    let info = probed(&path);
    assert_eq!(info.tracks.len(), 1);
    assert_eq!(info.attachments.len(), 1, "the cover");
    let audio = common(&info.tracks[0]);
    assert_eq!(
        (audio.number, audio.codec_id.as_deref()),
        (Some(1), Some("A_AAC"))
    );
    // ffmpeg writes the stream's title as `udta/name`
    assert_eq!(audio.title.as_deref(), Some("Commentary"));
    // ffmpeg's edit starts the media after its 1024 samples of priming, at
    // 44.1 kHz. The first frame comes before the edit's start
    let start = audio.mp4.and_then(|facts| facts.start_nanos);
    assert_eq!(start, Some(-1024 * 1_000_000_000 / 44100));
}

/// The linked ffmpeg copies a profile 7 Matroska source, its EL in band,
/// into an MP4
#[test]
fn a_profile_7_mp4_has_its_first_rpu_and_its_layers_bake() {
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&testing::ffmpeg(), dir.path());
    let source = source.path.to_string_lossy().into_owned();
    let args = ["-i", &source, "-c", "copy", "-strict", "unofficial"];
    let path = ffmpeg_to_file(dir.path(), "p7.mp4", &args);

    let info = probed(&path);
    let video = info.video(0).expect("a video track");
    let rpu = video.rpu.expect("the first RPU");
    assert_eq!(
        (rpu.profile, rpu.el_units, rpu.rpus_in_access_unit),
        (7, true, 1)
    );
    assert_eq!(video.common.frames, Some(FRAMES as u64));
    assert_eq!(video.common.number, Some(1));
    // ffmpeg's edit starts the media at its first frame, which the carry
    // takes
    let facts = video.common.mp4.unwrap();
    for feature in [Mp4Feature::Pass, Mp4Feature::Carry, Mp4Feature::Bake] {
        assert_eq!(facts.answer(feature), Mp4Answer::Served, "{feature:?}");
    }

    let tier = video.level.as_ref().and_then(|level| level.tier);
    assert!(tier.is_some(), "the record's SPS codes the tier");
}

/// ffmpeg writes no Dolby Vision record into an MP4 without `-strict
/// unofficial`. The first frame's RPU names the profile all the same. The
/// encode carries the RPUs, so a profile 7 track needs a target without its
/// enhancement layer, as out of Matroska. Converted to 8.1, nothing is lost
#[test]
fn an_encode_of_an_mp4_of_rpus_without_a_record_carries_its_dolby_vision() {
    let dir = tempfile::tempdir().unwrap();
    let source = DualLayerSource::write(&testing::ffmpeg(), dir.path());
    let source = source.path.to_string_lossy().into_owned();
    let path = ffmpeg_to_file(dir.path(), "p7.mp4", &["-i", &source, "-c", "copy"]);

    let info = probed(&path);
    let video = info.video(0).expect("a video track");
    assert_eq!(video.dovi, None);
    assert_eq!(video.hdr, HdrFormat::DolbyVision(DvProfile::P7));

    let mut spec = encoding_the_video(&info);
    let context = plan_context(&info);
    let dropped = SpecError::EncodeDropsEnhancementLayer {
        track: TrackRef::input(0),
        codec: crate::spec::VideoCodec::Hevc,
    };
    assert_eq!(spec.validate(&context), Err(vec![dropped]));
    if let Intents::Video(set) = &mut spec.transforms[0].intents {
        set.dolby_vision = Some(DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        });
    }

    assert_eq!(spec.validate(&context), Ok(()));
    let dolby_vision = (changes(&spec, &context).into_iter()).find_map(|change| match change {
        Change::Transform {
            change:
                TransformChange::DolbyVision {
                    from,
                    from_layer,
                    to,
                    to_layer,
                },
            ..
        } => Some((from, from_layer, to, to_layer)),
        _ => None,
    });
    let converted = (
        Some(DvProfile::P7),
        Some(Enhancement::Fel),
        Some(DvProfile::P8 { compat_id: 1 }),
        None,
    );
    assert_eq!(dolby_vision, Some(converted));
    let lost = |w: &Warning| matches!(w, Warning::DynamicMetadataLost { track, .. } if *track == TrackRef::input(0));
    assert!(!warnings(&spec, &context).iter().any(lost));
}

/// An RPU of profile 5 makes an IPT picture, which shows in wrong colours
/// once an encode drops the RPUs. The carry keeps them across the encode.
/// Where the reader does not serve the carry, an encode of a job kept from
/// the muxer drops them. The mux feeds the encode as the reader reads it,
/// and carries them
#[test]
fn an_encode_of_a_profile_5_mp4_without_a_record_is_warned_of_where_the_carry_is_refused() {
    let config = GenerateConfig::default();
    let rpu = (DoviRpu::profile5_config(&config).unwrap())
        .write_hevc_unspec62_nalu()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();

    let mut info = probed_mp4(dir.path(), vec![hevc_track(&[IDR, &rpu])]);
    let video = info.video(0).expect("a video track");
    assert_eq!(video.hdr, HdrFormat::DolbyVision(DvProfile::P5));

    let lost = Warning::IptPictureLosesDolbyVision {
        track: TrackRef::input(0),
        picture: DvProfile::P5,
    };
    let spec = encoding_the_video(&info);
    assert!(!warnings(&spec, &plan_context(&info)).contains(&lost));

    let refusal = Mp4Refusal::CarryEdit(CarryEditRefusal::EmptyEdit);
    let facts = info.tracks[0].common_mut().unwrap().mp4.as_mut().unwrap();
    facts.carry = Mp4Answer::Refused(refusal);
    assert!(!warnings(&spec, &plan_context(&info)).contains(&lost));
    // without a track_ID the track is not the muxer's
    info.tracks[0].common_mut().unwrap().number = None;
    assert!(warnings(&spec, &plan_context(&info)).contains(&lost));
}

#[test]
fn an_av1_mp4_has_its_first_rpu_and_what_its_stream_carries() {
    let dir = tempfile::tempdir().unwrap();
    let source = DynamicHdrAv1Source::write(&testing::ffmpeg(), dir.path());
    let source = source.matroska.to_string_lossy().into_owned();
    let args = ["-i", &source, "-c", "copy", "-strict", "unofficial"];
    let path = ffmpeg_to_file(dir.path(), "av1.mp4", &args);

    let info = probed(&path);
    let video = info.video(0).expect("a video track");
    assert_eq!(video.common.codec_id.as_deref(), Some("V_AV1"));
    assert_eq!(video.common.frames, Some(DYNAMIC_HDR_AV1_FRAMES as u64));
    assert!(video.rpu.is_some(), "the first unit's RPU");
    assert!(video.av1_in_band.is_some() && !video.av1_scalable);
    let facts = video.common.mp4.unwrap();
    assert_eq!(facts.pass, Mp4Answer::Served);
    assert_eq!(facts.bake, refused(Mp4Refusal::NoEnhancementLayer));
}

/// The reader does not read a file whose tracks share a track_ID. ffprobe
/// reads it, and so does the probe
#[test]
fn a_file_the_reader_refuses_keeps_opening_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=1"];
    let sound = ["-f", "lavfi", "-i", "sine=duration=1"];
    let codecs = ["-c:v", "mpeg4", "-c:a", "aac"];
    let args = [&picture[..], &sound, &codecs].concat();
    let path = ffmpeg_to_file(dir.path(), "odd.mp4", &args);
    // the track_ID of a `tkhd` of version 0 follows its type, its version
    // and flags and its two times. The second track takes the first's
    let mut file = std::fs::read(&path).unwrap();
    let kinds = file.windows(4).enumerate();
    let headers: Vec<usize> = kinds
        .filter(|(_, kind)| kind == b"tkhd")
        .map(|(at, _)| at)
        .collect();
    file[headers[1] + 16..headers[1] + 20].copy_from_slice(&1u32.to_be_bytes());
    std::fs::write(&path, file).unwrap();

    let info = probed(&path);
    let reason = info.container.mp4_reader_failure.clone().unwrap();
    assert_eq!(reason, "moov: two tracks have track_ID 1");
    let note = info.container.mp4_reader_note().unwrap();
    assert_eq!(
        note,
        format!("remuxkit's MP4 reader does not read the file: {reason}")
    );
    let video = common(&info.tracks[0]);
    assert_eq!((video.number, video.mp4), (None, None));
    let answer = video.mp4_answer(&info.container, Mp4Feature::Extraction);
    let refusal = answer.and_then(Mp4Answer::refusal);
    assert_eq!(refusal, Some(Mp4Refusal::FileUnread));

    // a Matroska track has no answer
    let matroska = testing::matroska_info(vec![testing::video(0)]);
    let answer = (common(&matroska.tracks[0])).mp4_answer(&matroska.container, Mp4Feature::Pass);
    assert_eq!(answer, None);
}

/// The reader reads a fragmented file, and the muxer takes its tracks by
/// what the reader says of each. That lies apart from what the rest of the
/// plan reads, which takes the file as one the reader does not read
#[test]
fn a_fragmented_files_tracks_have_the_readers_facts_apart() {
    let dir = tempfile::tempdir().unwrap();
    let sound = ["-f", "lavfi", "-i", "sine=duration=1"];
    let fragmented = ["-c:a", "aac", "-movflags", "frag_keyframe+empty_moov"];
    let path = ffmpeg_to_file(dir.path(), "frag.m4a", &[&sound[..], &fragmented].concat());

    let info = probed(&path);
    assert!(info.container.mp4_fragmented);
    assert_eq!(info.container.mp4_reader_failure, None);
    let note = info.container.mp4_reader_note();
    let alone = "remuxkit's MP4 reader reads a fragmented file for a remux alone";
    assert_eq!(note.as_deref(), Some(alone));
    let audio = common(&info.tracks[0]);
    assert_eq!((audio.number, audio.mp4), (None, None));
    // each other feature of the reader is refused for the file
    let answer = audio.mp4_answer(&info.container, Mp4Feature::Extraction);
    assert_eq!(
        answer.and_then(Mp4Answer::refusal),
        Some(Mp4Refusal::Fragmented)
    );
    let read = audio.fragmented.unwrap();
    assert_eq!(read.track_id, 1);
    assert_eq!(read.facts.extraction, Mp4Answer::Served);
    assert_eq!(read.facts.first_block_nanos, Some(0));
    assert_eq!(audio.reader_facts(), Some(read.facts));
    // the details show what the plan answers
    let shown = audio.reader_facts_as_planned().unwrap();
    let refused = Mp4Answer::Refused(Mp4Refusal::Fragmented);
    assert_eq!(
        [shown.extraction, shown.pass, shown.carry, shown.bake],
        [refused; 4]
    );
    assert_eq!(shown.first_block_nanos, read.facts.first_block_nanos);

    // a flat file's track has its facts where the whole plan reads them
    let flat = ffmpeg_to_file(
        dir.path(),
        "flat.m4a",
        &[&sound[..], &["-c:a", "aac"]].concat(),
    );
    let info = probed(&flat);
    let audio = common(&info.tracks[0]);
    assert!(audio.mp4.is_some() && audio.fragmented.is_none());
    assert!(!info.container.mp4_fragmented);
    assert_eq!(info.container.mp4_reader_note(), None);
}

/// Cut and flipped copies of the built file. They reach the parsers of the
/// SPS, the SEI and the AV1 sequence header
#[test]
fn the_probes_read_of_a_damaged_mp4_fails_or_reads_but_never_panics() {
    let file = built_file();
    for length in 0..file.len() {
        let _ = read_tracks_from(&mut Cursor::new(&file[..length]));
    }

    let mut damaged = file.clone();
    for at in 0..file.len() {
        for flip in [0xFF, 0x80, 0x01] {
            damaged[at] ^= flip;
            let _ = read_tracks_from(&mut Cursor::new(&damaged));
            damaged[at] ^= flip;
        }
    }
}

#[test]
fn a_track_name_loses_the_padding_mkvmerge_strips() {
    assert_eq!(track_name(b" \tName\r\n\0").as_deref(), Some("Name"));
    assert_eq!(track_name(b"Two words").as_deref(), Some("Two words"));
    assert_eq!(track_name(b"\0\0 "), None);
    assert_eq!(track_name(b""), None);
}

#[test]
fn a_streams_id_is_its_track_id_in_hexadecimal() {
    let stream = |id: &str| vec![("id".to_owned(), FfprobeValue::Scalar(id.into()))];
    assert_eq!(stream_track_id(Some(&stream("0x1f"))), Some(31));
    assert_eq!(stream_track_id(Some(&stream("1"))), None);
    assert_eq!(stream_track_id(Some(&Vec::new())), None);
    assert_eq!(stream_track_id(None), None);
}

/// A track under ISO's handler of subtitles, `subt`, whose sample entry the
/// reader has no row for is subtitles of that entry: here CEA-608 captions,
/// which ffprobe lists as subtitles. A remux leaves it out, and its words
/// say what it is
#[test]
fn a_subt_track_of_an_entry_of_no_row_is_subtitles_of_that_entry() {
    let dir = tempfile::tempdir().unwrap();
    let cues = vec![Mp4Sample::new(b"cue", 40), Mp4Sample::new(b"cue", 40)];
    let text = Mp4Track::new(2, b"subt", sample_entry(b"c608", &[], &[]), 1000, cues);
    let info = probed_mp4(dir.path(), vec![hevc_track(&[IDR]), text]);

    let text_facts = facts(numbered(&info, 2));
    let entry = Uncarried::SubtitleEntry(FourCc(*b"c608"));
    assert_eq!(text_facts.uncarried, Some(entry));
    let left_out = text_facts.left_out_of_a_remux().expect("left out");
    assert_eq!(
        left_out.to_string(),
        "is subtitles of a c608 sample entry, which remuxkit does not carry into Matroska"
    );
}
