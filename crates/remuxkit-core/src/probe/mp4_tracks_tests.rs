use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::generate::GenerateConfig;
use mp4ameta::{Img, ImgFmt, Tag};

use std::io::Cursor;
use std::path::Path;

use super::mp4_tracks::{read_tracks_from, stream_track_id, track_name};
use super::{
    DvProfile, Enhancement, FfprobeValue, HdrFormat, MediaInfo, MkvmergeMislabel, Mp4Answer,
    Mp4Facts, Mp4Feature, Mp4Refusal, ProjectionPose, Track, TrackCommon, TrackHeader, TrackKind,
    UnreadByMkvmerge,
};
use crate::changes::{Change, TransformChange, changes};
use crate::dovi::{
    AMF_SPS, Nal, Obu, Unit, av1c, scalable_shown, static_hdr10_nals, static_hdr10_obus, unit,
};
use crate::fel::compose_track_tests::{DualLayerSource, FRAMES};
use crate::mp4::{CarryEditRefusal, EditRefusal, EntryRefusal, FourCc, Refusal};
use crate::ops::encode::frames_ffmpeg_reads;
use crate::spec::{
    DolbyVision, DvTarget, Intents, RemuxSpec, SpecError, TrackRef, TrackTransform, VideoIntents,
    derived_baseline,
};
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::av1::{DYNAMIC_HDR_AV1_FRAMES, DynamicHdrAv1Source, rpu_obu};
use crate::testing::{
    self, Mp4Edit, Mp4File, Mp4Sample, Mp4Track, dev_tool, enda, esds, ffmpeg_to_file, hevc_frame,
    hvcc, lpcm_entry, mp4_box, mp4_full_box, pcm_sound_entry, pcmc, plan_context, probed, rpu_nal,
    run_mkvmerge, sample_entry, sound_entry, timed_text_entry, timed_text_sample, visual_entry,
    wave, x265_encode,
};
use crate::warnings::{Warning, warnings};

const IDR: Nal = &[0x26, 0x01, 0xAF, 0x10];
const TRAIL: Nal = &[0x02, 0x01, 0xD0, 0x30];
/// A unit of the enhancement layer, wrapped in NAL type 63
const EL: Nal = &[0x7E, 0x01, 0x7E, 0x01, 0xAA];

/// The sequence header OBU SVT-AV1 writes for a 64 by 48 picture of 10
/// bits in BT.2020 and PQ
const SEQUENCE_HEADER: Obu = &[
    0x0A, 0x0E, 0x02, 0x00, 0x00, 0x05, 0x55, 0x7F, 0xBC, 0x6A, 0xF9, 0x50, 0x20, 0x20, 0x90, 0x40,
];

/// A `tkhd` matrix that turns the picture a quarter
const QUARTER_TURN: [i32; 9] = [0, -0x1_0000, 0, 0x1_0000, 0, 0, 0, 0, 0x4000_0000];

/// The track whose number, its `tkhd` track_ID, is `number`
fn numbered(info: &MediaInfo, number: u64) -> &Track {
    (info.tracks.iter())
        .find(|track| track.common().is_some_and(|c| c.number == Some(number)))
        .unwrap_or_else(|| panic!("no track {number}"))
}

fn common(track: &Track) -> &TrackCommon {
    track.common().expect("a track of a kind")
}

fn facts(track: &Track) -> Mp4Facts {
    common(track).mp4.expect("the reader's facts")
}

fn refused(refusal: Mp4Refusal) -> Mp4Answer {
    Mp4Answer::Refused(refusal)
}

/// An AAC entry of 48 kHz stereo
fn aac() -> Vec<u8> {
    sound_entry(b"mp4a", 0, 2, 16, 48000, &[esds(0x40, Some(&[0x11, 0x90]))])
}

/// An HEVC track keyed 1 of three frames of 40 ms: `first`, then two of
/// `TRAIL`. Its record holds `AMF_SPS` and the SEI of `P3_1000_HDR10`
fn hevc_track(first: Unit) -> Mp4Track {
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
fn probed_mp4(dir: &Path, tracks: Vec<Mp4Track>) -> MediaInfo {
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

/// mkvmerge reads a chunk at a time of a track whose `stsz` gives every
/// sample one size. It passes an entry it has no packetizer of through
#[test]
fn a_track_the_table_has_no_row_of_counts_its_chunks_when_its_samples_are_of_one_size() {
    let dir = tempfile::tempdir().unwrap();
    let entry = sound_entry(b"ulaw", 0, 1, 8, 8000, &[]);
    let samples = (0..12).map(|n| Mp4Sample::new(&[n], 1)).collect();
    let mut ulaw = Mp4Track::new(1, b"soun", entry, 8000, samples);
    ulaw.constant_size = true;
    // chunks of 5, 5 and 2 samples
    ulaw.chunk_sizes = vec![5];
    let info = probed_mp4(dir.path(), vec![ulaw]);

    let ulaw = numbered(&info, 1);
    let read = (common(ulaw).codec_id.as_deref(), common(ulaw).frames);
    assert_eq!(read, (None, Some(3)));
    let passed_through = Some(MkvmergeMislabel::QuickTimeAudio);
    assert_eq!(facts(ulaw).mkvmerge_mislabel, passed_through);
}

/// mkvmerge's PCM packetizer reads 8-bit `twos`. Its FLAC packetizer reads
/// `fLaC` without a `dfLa`. The reader has no entry of either
#[test]
fn an_entry_the_reader_refuses_and_mkvmerge_packetizes_is_not_mislabelled() {
    let dir = tempfile::tempdir().unwrap();
    let entries = [
        sound_entry(b"twos", 0, 2, 8, 48000, &[]),
        sound_entry(b"fLaC", 0, 2, 16, 48000, &[]),
    ];
    let tracks = (entries.into_iter().zip(1..)).map(|(entry, track_id)| {
        let samples = (0..2).map(|_| Mp4Sample::new(&[0; 8], 1024)).collect();
        Mp4Track::new(track_id, b"soun", entry, 48000, samples)
    });
    let info = probed_mp4(dir.path(), tracks.collect());

    for number in [1, 2] {
        let track = numbered(&info, number);
        assert_eq!(common(track).codec_id, None, "track {number}");
        assert_eq!(facts(track).mkvmerge_mislabel, None, "track {number}");
    }
}

/// ffmpeg writes µ-law into a MOV as samples of one byte, in chunks
/// between the video's. Runs with MKVToolNix in tools/. mkvmerge writes a
/// block for each chunk. It passes the track through as `A_QUICKTIME`,
/// which the plan warns of and verify accepts
#[test]
fn a_mu_law_track_counts_the_blocks_mkvmerge_writes_of_it() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=3"];
    let sound = ["-f", "lavfi", "-i", "sine=sample_rate=8000:duration=3"];
    let codecs = ["-c:v", "mpeg4", "-c:a", "pcm_mulaw"];
    let args = [&picture[..], &sound, &codecs].concat();
    let path = ffmpeg_to_file(dir.path(), "ulaw.mov", &args);
    let info = probed(&path);
    let ulaw = common(&info.tracks[1]);
    assert_eq!(ulaw.codec_id, None);
    let frames = ulaw.frames.expect("the reader's count");
    assert!(frames < 24_000, "{frames} of 24,000 samples");

    let output = dir.path().join("out.mkv");
    let (input_text, output_text) = (path.to_string_lossy(), output.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input_text]);
    let remuxed = probed(&output);
    assert_eq!(common(&remuxed.tracks[1]).frames, Some(frames));
    let spec = RemuxSpec::keeping_all(&info, &path, &output);
    let found = crate::ops::remux::verify(&spec, &plan_context(&info), &remuxed);
    assert!(found.is_empty(), "{found:?}");
    let codec_id = common(&remuxed.tracks[1]).codec_id.as_deref();
    assert_eq!(codec_id, Some("A_QUICKTIME"));
    let warned = warnings(&spec, &plan_context(&info));
    let mislabelled = |w: &Warning| matches!(w, Warning::Mp4TrackMislabelled { .. });
    assert!(warned.iter().any(mislabelled), "{warned:?}");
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

/// mkvmerge passes TrueHD, and each PCM entry its PCM packetizer does not
/// take, through as `A_QUICKTIME`. It writes big-endian `in24`, and the
/// big-endian floats of `lpcm`, as little-endian PCM without swapping
/// them. It writes the rest right
#[test]
fn the_tracks_mkvmerge_would_write_mislabelled_are_named() {
    let quicktime = Some(MkvmergeMislabel::QuickTimeAudio);
    let unswapped = Some(MkvmergeMislabel::UnswappedBigEndian);
    let cases = [
        (sound_entry(b"mlpa", 0, 2, 16, 48000, &[]), quicktime),
        (pcm_sound_entry(b"ipcm", 16, &[pcmc(true, 16)]), quicktime),
        (pcm_sound_entry(b"ipcm", 16, &[pcmc(false, 24)]), quicktime),
        (pcm_sound_entry(b"fpcm", 16, &[pcmc(true, 32)]), quicktime),
        (pcm_sound_entry(b"fpcm", 16, &[pcmc(false, 64)]), quicktime),
        (pcm_sound_entry(b"fl32", 32, &[]), quicktime),
        (
            pcm_sound_entry(b"fl32", 32, &[wave(&[enda(true)])]),
            quicktime,
        ),
        (pcm_sound_entry(b"fl64", 64, &[]), quicktime),
        (pcm_sound_entry(b"in32", 32, &[]), quicktime),
        (pcm_sound_entry(b"in32", 32, &[enda(true)]), quicktime),
        (pcm_sound_entry(b"in24", 24, &[]), unswapped),
        (lpcm_entry(1 | 2, 32), unswapped),
        (pcm_sound_entry(b"in24", 24, &[wave(&[enda(true)])]), None),
        (pcm_sound_entry(b"twos", 16, &[]), None),
        (pcm_sound_entry(b"sowt", 24, &[]), None),
        (pcm_sound_entry(b"raw ", 8, &[]), None),
        (lpcm_entry(1, 64), None),
        (lpcm_entry(2 | 4, 16), None),
        (lpcm_entry(4, 24), None),
        (aac(), None),
    ];
    let tracks = (cases.iter().zip(1..)).map(|((entry, _), track_id)| {
        let samples = (0..4).map(|_| Mp4Sample::new(&[0; 48], 1)).collect();
        Mp4Track::new(track_id, b"soun", entry.clone(), 48000, samples)
    });
    let dir = tempfile::tempdir().unwrap();
    let info = probed_mp4(dir.path(), tracks.collect());

    for ((_, mislabel), number) in cases.iter().zip(1..) {
        let track = numbered(&info, number);
        assert!(
            common(track).codec_id.is_some(),
            "track {number} has an entry"
        );
        assert_eq!(facts(track).mkvmerge_mislabel, *mislabel, "track {number}");
    }
}

/// mkvmerge passes Dolby Vision AVC and AV1 through as `V_QUICKTIME`. It
/// reads Dolby Vision HEVC as HEVC
#[test]
fn the_dolby_vision_video_mkvmerge_would_pass_through_is_named() {
    let quicktime = Some(MkvmergeMislabel::QuickTimeVideo);
    let avcc = mp4_box(b"avcC", &[1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0]);
    let av1c = mp4_box(b"av1C", &av1c(2, &[SEQUENCE_HEADER.to_vec()]));
    let hvcc = mp4_box(b"hvcC", &hvcc(&[AMF_SPS]));
    let cases = [
        (b"dva1", &avcc, quicktime),
        (b"dvav", &avcc, quicktime),
        (b"dav1", &av1c, quicktime),
        (b"avc1", &avcc, None),
        (b"av01", &av1c, None),
        (b"dvh1", &hvcc, None),
        (b"dvhe", &hvcc, None),
    ];
    let tracks = (cases.iter().zip(1..)).map(|((fourcc, config, _), track_id)| {
        let entry = visual_entry(fourcc, 64, 48, &[config.to_vec()]);
        let samples = vec![Mp4Sample::new(&[0; 16], 40)];
        let mut video = Mp4Track::new(track_id, b"vide", entry, 1000, samples);
        (video.width, video.height) = (64, 48);

        video
    });
    let dir = tempfile::tempdir().unwrap();
    let info = probed_mp4(dir.path(), tracks.collect());

    for ((fourcc, _, mislabel), number) in cases.iter().zip(1..) {
        let track = numbered(&info, number);
        let fourcc = String::from_utf8_lossy(&fourcc[..]);
        assert!(common(track).codec_id.is_some(), "{fourcc} has an entry");
        assert_eq!(facts(track).mkvmerge_mislabel, *mislabel, "{fourcc}");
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

#[test]
fn a_kept_track_whose_tables_disagree_is_warned_of() {
    let info = probed_built_file();
    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");

    let found: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TablesDisagree { .. }))
        .collect();
    let counts = facts(numbered(&info, 6)).table_mismatch.unwrap();
    let disagree = Warning::Mp4TablesDisagree {
        track: TrackRef::input(4),
        kind: TrackKind::Audio,
        counts,
    };
    assert_eq!(found, [disagree]);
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
/// Where the reader does not serve the carry, the encode drops them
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

/// The reader refuses a fragmented file. ffprobe reads it, and so does the
/// probe
#[test]
fn a_file_the_reader_refuses_keeps_opening_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=1"];
    let fragmented = ["-c:v", "mpeg4", "-movflags", "frag_keyframe+empty_moov"];
    let path = ffmpeg_to_file(
        dir.path(),
        "frag.mp4",
        &[&picture[..], &fragmented].concat(),
    );

    let info = probed(&path);
    let reason = info.container.mp4_reader_failure.as_deref();
    assert_eq!(reason, Some("the file is fragmented"));
    let note = info.container.mp4_reader_note().unwrap();
    assert!(note.ends_with(": the file is fragmented"), "{note}");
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

/// mkvmerge reads no QuickTime text, and leaves the track out of the
/// output. ffprobe shows it as subtitles
#[test]
fn a_kept_quicktime_text_track_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let cues = dir.path().join("cues.srt");
    std::fs::write(&cues, "1\n00:00:00,100 --> 00:00:00,500\nhello\n").unwrap();
    let cues = cues.to_string_lossy().into_owned();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=1"];
    let streams = [
        "-i", &cues, "-map", "0", "-map", "1", "-c:v", "mpeg4", "-c:s", "mov_text",
    ];
    let path = ffmpeg_to_file(dir.path(), "text.mov", &[&picture[..], &streams].concat());

    let info = probed(&path);
    let text = &info.tracks[1];
    assert!(matches!(text, Track::Subtitle(_)), "{text:?}");
    let quicktime_text = Mp4Refusal::Entry(EntryRefusal::QuickTimeText);
    assert_eq!(facts(text).extraction, refused(quicktime_text));
    let unread = Some(UnreadByMkvmerge::QuickTimeText);
    assert_eq!(facts(text).unread_by_mkvmerge, unread);

    let spec = RemuxSpec::keeping_all(&info, &path, dir.path().join("out.mkv"));
    let left_out: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .collect();
    let text_track = Warning::Mp4TrackLeftOut {
        track: TrackRef::input(1),
        kind: TrackKind::Subtitle,
        unread: UnreadByMkvmerge::QuickTimeText,
    };
    assert_eq!(left_out, [text_track]);

    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let output = dir.path().join("out.mkv");
    let (output_text, input) = (output.to_string_lossy(), path.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input]);
    assert_eq!(crate::matroska::identify(&output).unwrap().tracks.len(), 1);
}

/// mkvmerge leaves out a QuickTime text track by its entry, whatever its
/// edit list
#[test]
fn a_quicktime_text_track_whose_edits_are_refused_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let cues = [timed_text_sample("One", &[]), timed_text_sample("Two", &[])];
    let cues = cues.iter().map(|cue| Mp4Sample::new(cue, 30)).collect();
    let mut text = Mp4Track::new(2, b"text", sample_entry(b"text", &[], &[]), 1000, cues);
    text.edits = Some(vec![Mp4Edit::new(20, 0), Mp4Edit::new(20, 30)]);

    let info = probed_mp4(dir.path(), vec![hevc_track(&[IDR]), text]);
    let text_facts = facts(numbered(&info, 2));
    let several = Refusal::Edits(EditRefusal::SeveralMediaEdits(2));
    assert_eq!(text_facts.extraction, refused(Mp4Refusal::Track(several)));
    let unread = Some(UnreadByMkvmerge::QuickTimeText);
    assert_eq!(text_facts.unread_by_mkvmerge, unread);

    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");
    let left_out = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .count();
    assert_eq!(left_out, 1);
}

/// mkvmerge reads no track of a `clcp` handler, which holds CEA-608, and
/// no timed text under a `subt` handler. ffprobe shows each as subtitles,
/// and the reader serves the timed text
#[test]
fn a_kept_track_mkvmerge_does_not_read_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let cue = timed_text_sample("One", &[]);
    let cues = || vec![Mp4Sample::new(&cue, 30), Mp4Sample::new(&cue, 30)];
    let captions = Mp4Track::new(2, b"clcp", sample_entry(b"c608", &[], &[]), 1000, cues());
    let text = Mp4Track::new(3, b"subt", timed_text_entry(), 1000, cues());
    let info = probed_mp4(dir.path(), vec![hevc_track(&[IDR]), captions, text]);
    assert_eq!(facts(numbered(&info, 3)).extraction, Mp4Answer::Served);

    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");
    let left_out: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .collect();
    let left_out_of = |track, handler: &[u8; 4]| Warning::Mp4TrackLeftOut {
        track: TrackRef::input(track),
        kind: TrackKind::Subtitle,
        unread: UnreadByMkvmerge::Handler(handler.into()),
    };
    assert_eq!(left_out, [left_out_of(1, b"clcp"), left_out_of(2, b"subt")]);

    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let (input, output) = (dir.path().join("in.mp4"), dir.path().join("out.mkv"));
    let (input_text, output_text) = (input.to_string_lossy(), output.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input_text]);
    assert_eq!(crate::matroska::identify(&output).unwrap().tracks.len(), 1);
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
