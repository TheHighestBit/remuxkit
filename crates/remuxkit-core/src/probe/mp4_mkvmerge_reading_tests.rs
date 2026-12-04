use super::mp4_tracks_tests::{
    IDR, SEQUENCE_HEADER, aac, common, facts, hevc_track, numbered, probed_mp4, refused,
};
use super::{MkvmergeMislabel, Mp4Answer, Mp4Refusal, Track, TrackKind, UnreadByMkvmerge};
use crate::dovi::{AMF_SPS, av1c};
use crate::mp4::{EditRefusal, Refusal};
use crate::ops::mux::muxes;
use crate::spec::{RemuxSpec, TrackRef};
use crate::testing::{
    Mp4Edit, Mp4Sample, Mp4Track, dev_tool, enda, esds, ffmpeg_to_file, hvcc, lpcm_entry, mp4_box,
    pcm_sound_entry, pcmc, plan_context, probed, run_mkvmerge, sample_entry, sound_entry,
    timed_text_entry, timed_text_sample, visual_entry, wave,
};
use crate::warnings::{Warning, warnings};

/// A track keyed `track_id` of a `handler` and of sample entry `entry`, of
/// twelve samples of `size` bytes and 40 ms, all sync samples. `stsz`
/// gives the samples one size. They lie in chunks of 5, 5 and 2
fn of_one_size(track_id: u32, handler: &[u8; 4], entry: Vec<u8>, size: usize) -> Mp4Track {
    let samples = (0..12)
        .map(|n| Mp4Sample::new(&vec![n; size], 40))
        .collect();
    let mut track = Mp4Track::new(track_id, handler, entry, 1000, samples);
    (track.constant_size, track.chunk_sizes) = (true, vec![5]);
    (track.width, track.height) = (64, 48);

    track
}

/// mkvmerge turns the one size `stsz` gives every sample into a size a
/// sample, and reads a block a sample. It reads a chunk at a time of
/// samples of one byte, and of sound of its PCM types. It passes an entry
/// it has no packetizer of through
#[test]
fn a_track_the_table_has_no_row_of_counts_the_blocks_mkvmerge_reads_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (b"vide", visual_entry(b"dvc ", 64, 48, &[]), 3, 12),
        (b"soun", sound_entry(b"ima4", 0, 2, 8, 8000, &[]), 2, 12),
        (b"soun", sound_entry(b"ima4", 0, 1, 8, 8000, &[]), 1, 3),
        // unsigned PCM of 16 bits has no Matroska CodecID
        (b"soun", lpcm_entry(0, 16), 2, 3),
    ];
    let tracks = (cases.iter().zip(1..))
        .map(|((handler, entry, size, _), id)| of_one_size(id, handler, entry.clone(), *size));
    let info = probed_mp4(dir.path(), tracks.collect());

    for ((_, _, _, frames), number) in cases.iter().zip(1..) {
        let track = numbered(&info, number);
        let read = (common(track).codec_id.as_deref(), common(track).frames);
        assert_eq!(read, (None, Some(*frames)), "track {number}");
    }
    let passed_through = Some(MkvmergeMislabel::QuickTimeAudio);
    assert_eq!(facts(numbered(&info, 3)).mkvmerge_mislabel, passed_through);
}

/// The reader serves the tracks of MPEG-4 part 2, MJPEG, ProRes, DNxHR,
/// H.263, AMR, A-law and QuickTime text, each under its CodecID. What
/// mkvmerge makes of each stays its own. mkvmerge packetizes MPEG-4 part 2
/// and the ProRes types it knows (`codec.cpp:136-155`). It passes through
/// as QuickTime `ap4x`, MJPEG, DNxHR, H.263, AMR and A-law
/// (`r_qtmp4.cpp:2094-2159`). It leaves QuickTime text out.
///
/// The probe gives MPEG-4 part 2 the display size of its video object
/// layer's pixel aspect ratio: 352 by 288 pixels of 128:117 at 385 by 288.
/// A text sample of no text counts no frame, as a `tx3g` sample's
#[test]
fn the_reader_serves_each_codec_mkvmerge_writes_wrong_and_says_what_mkvmerge_does() {
    let dir = tempfile::tempdir().unwrap();
    // random_accessible_vol 0, video_object_type_indication 1,
    // is_object_layer_identifier 0, then the extended ratio 15 of 128:117
    let vol = [0, 0, 1, 0x20, 0, 0xBE, 0x01, 0xD4];
    let video_quicktime = Some(MkvmergeMislabel::QuickTimeVideo);
    let audio_quicktime = Some(MkvmergeMislabel::QuickTimeAudio);
    let cases = [
        (
            b"vide",
            visual_entry(b"mp4v", 352, 288, &[esds(0x20, Some(&vol))]),
            "V_MPEG4/ISO/ASP",
            None,
        ),
        (
            b"vide",
            visual_entry(b"jpeg", 64, 48, &[]),
            "V_MJPEG",
            video_quicktime,
        ),
        (
            b"vide",
            visual_entry(b"apch", 64, 48, &[]),
            "V_PRORES",
            None,
        ),
        (
            b"vide",
            visual_entry(b"ap4x", 64, 48, &[]),
            "V_PRORES",
            video_quicktime,
        ),
        (
            b"vide",
            visual_entry(b"AVdh", 64, 48, &[]),
            "V_QUICKTIME",
            video_quicktime,
        ),
        (
            b"vide",
            visual_entry(b"s263", 64, 48, &[]),
            "V_MS/VFW/FOURCC",
            video_quicktime,
        ),
        (
            b"soun",
            sound_entry(b"samr", 0, 1, 16, 8000, &[]),
            "A_MS/ACM",
            audio_quicktime,
        ),
        (
            b"soun",
            sound_entry(b"alaw", 0, 1, 16, 8000, &[]),
            "A_MS/ACM",
            audio_quicktime,
        ),
        (
            b"text",
            sample_entry(b"text", &[0; 51], &[]),
            "S_TEXT/UTF8",
            None,
        ),
    ];
    let tracks = (cases.iter().zip(1..)).map(|((handler, entry, _, _), id)| {
        let size = if &entry[4..8] == b"alaw" { 1 } else { 4 };
        of_one_size(id, handler, entry.clone(), size)
    });
    let mut tracks: Vec<Mp4Track> = tracks.collect();
    // `tkhd` states the picture's own size
    (tracks[0].width, tracks[0].height) = (352, 288);
    let cues = [
        timed_text_sample("a", &[]),
        vec![0, 0],
        timed_text_sample("b", &[]),
    ];
    let cues = cues.iter().map(|cue| Mp4Sample::new(cue, 40)).collect();
    tracks.push(Mp4Track::new(
        10,
        b"text",
        sample_entry(b"text", &[0; 51], &[]),
        1000,
        cues,
    ));
    let info = probed_mp4(dir.path(), tracks);

    for ((_, _, codec_id, mislabel), number) in cases.iter().zip(1..) {
        let track = numbered(&info, number);
        assert_eq!(
            common(track).codec_id.as_deref(),
            Some(*codec_id),
            "{number}"
        );
        assert_eq!(facts(track).extraction, Mp4Answer::Served, "{number}");
        assert_eq!(
            facts(track).mkvmerge_mislabel,
            *mislabel,
            "{codec_id} {number}"
        );
    }
    let unread = |number| facts(numbered(&info, number)).unread_by_mkvmerge;
    assert_eq!(unread(9), Some(UnreadByMkvmerge::QuickTimeText));
    assert!((1..9).all(|number| unread(number).is_none()));
    let Track::Video(mpeg4) = numbered(&info, 1) else {
        panic!("track 1 is a picture");
    };
    assert_eq!(mpeg4.display_size, Some((385, 288)));
    assert_eq!(common(numbered(&info, 10)).frames, Some(2));
}

/// A `dvc ` track the table has no row of is read a block a sample. Its
/// empty edit of 100 ms and its media edit from the seventh frame, a sync
/// sample, keep six frames from 100 ms, as mkvmerge keeps them. A block a
/// chunk would keep from the sixth frame
#[test]
fn a_track_the_table_has_no_row_of_keeps_its_samples_from_its_edit() {
    let dir = tempfile::tempdir().unwrap();
    let mut dv = of_one_size(1, b"vide", visual_entry(b"dvc ", 64, 48, &[]), 3);
    dv.edits = Some(vec![Mp4Edit::new(100, -1), Mp4Edit::new(0, 240)]);
    let info = probed_mp4(dir.path(), vec![dv]);
    let dv = numbered(&info, 1);
    assert_eq!(common(dv).frames, Some(6));
    assert_eq!(facts(dv).start_nanos, Some(100_000_000));
}

/// mkvmerge's PCM packetizer reads unsigned 16-bit `lpcm`. Its FLAC
/// packetizer reads `fLaC` without a `dfLa`. The reader has no entry of
/// either
#[test]
fn an_entry_the_reader_refuses_and_mkvmerge_packetizes_is_not_mislabelled() {
    let dir = tempfile::tempdir().unwrap();
    let entries = [
        lpcm_entry(0, 16),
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
/// between the video's. Runs with MKVToolNix in tools/. remuxkit's reader
/// takes the track as `A_MS/ACM`. mkvmerge writes a block for each chunk,
/// and passes the track through as `A_QUICKTIME`. remuxkit's muxer takes
/// the plain job, and the plan warns of no passthrough
#[test]
fn a_mu_law_track_is_the_muxers_where_mkvmerge_would_pass_it_through() {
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
    assert_eq!(ulaw.codec_id.as_deref(), Some("A_MS/ACM"));
    let passed_through = Some(MkvmergeMislabel::QuickTimeAudio);
    assert_eq!(facts(&info.tracks[1]).mkvmerge_mislabel, passed_through);
    let frames = ulaw.frames.expect("the reader's count");
    assert!(frames < 24_000, "{frames} of 24,000 samples");

    let output = dir.path().join("out.mkv");
    let (input_text, output_text) = (path.to_string_lossy(), output.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input_text]);
    let remuxed = probed(&output);
    assert_eq!(common(&remuxed.tracks[1]).frames, Some(frames));
    let codec_id = common(&remuxed.tracks[1]).codec_id.as_deref();
    assert_eq!(codec_id, Some("A_QUICKTIME"));
    let spec = RemuxSpec::keeping_all(&info, &path, &output);
    assert!(muxes(&spec, std::slice::from_ref(&info)));
    let warned = warnings(&spec, &plan_context(&info));
    let mislabelled = |w: &Warning| matches!(w, Warning::Mp4TrackMislabelled { .. });
    assert!(!warned.iter().any(mislabelled), "{warned:?}");
}

/// mkvmerge passes TrueHD, and each PCM entry its PCM packetizer does not
/// take, through as `A_QUICKTIME`. It writes big-endian `in24`, and the
/// big-endian floats of `lpcm`, as little-endian PCM without swapping
/// them. It writes signed 8-bit samples as they are, under a CodecID of
/// unsigned ones. It writes the rest right
#[test]
fn the_tracks_mkvmerge_would_write_mislabelled_are_named() {
    let quicktime = Some(MkvmergeMislabel::QuickTimeAudio);
    let unswapped = Some(MkvmergeMislabel::UnswappedBigEndian);
    let signed = Some(MkvmergeMislabel::SignedAsUnsigned);
    let cases = [
        (pcm_sound_entry(b"twos", 8, &[]), signed),
        (pcm_sound_entry(b"sowt", 8, &[]), signed),
        (lpcm_entry(4, 8), signed),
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

/// mkvmerge packetizes MPEG-1 and MPEG-2, MPEG-4 part 2, AVC, HEVC, AV1,
/// Sorenson Video 1, ProRes, VP8 and VP9, whatever the case of the entry's
/// type. It passes any other video through as `V_QUICKTIME`: MJPEG, DV,
/// DNxHD, ProRes 4444 XQ and H.263 among them. An `esds` object type of
/// video goes before the type of an `mp4v` entry
#[test]
fn each_video_mkvmerge_has_no_packetizer_of_is_named() {
    let quicktime = Some(MkvmergeMislabel::QuickTimeVideo);
    let mpeg4_visual = [esds(0x20, Some(&[0, 0, 1, 0xB0]))];
    let mpeg2_visual = [esds(0x61, None)];
    let jpeg = [esds(0x6C, None)];
    let avcc = [mp4_box(b"avcC", &[1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0])];
    let cases: [(&[u8; 4], &[Vec<u8>], _); 16] = [
        (b"jpeg", &[], quicktime),
        (b"dvc ", &[], quicktime),
        (b"AVdn", &[], quicktime),
        (b"ap4x", &[], quicktime),
        (b"s263", &[], quicktime),
        (b"mp4v", &mpeg4_visual, None),
        (b"mp4v", &mpeg2_visual, None),
        // an object type mkvmerge does not know leaves the type to decide
        (b"mp4v", &jpeg, None),
        (b"AVC1", &avcc, None),
        (b"x264", &avcc, None),
        (b"apch", &[], None),
        (b"ap4h", &[], None),
        (b"SVQ1", &[], None),
        (b"VP80", &[], None),
        (b"vp09", &[], None),
        (b"xvid", &[], None),
    ];
    let tracks = (cases.iter().zip(1..)).map(|((fourcc, boxes, _), track_id)| {
        let entry = visual_entry(fourcc, 64, 48, boxes);
        let samples = vec![Mp4Sample::new(&[0; 16], 40)];
        let mut video = Mp4Track::new(track_id, b"vide", entry, 1000, samples);
        (video.width, video.height) = (64, 48);

        video
    });
    let dir = tempfile::tempdir().unwrap();
    let info = probed_mp4(dir.path(), tracks.collect());

    for ((fourcc, _, mislabel), number) in cases.iter().zip(1..) {
        let fourcc = String::from_utf8_lossy(&fourcc[..]);
        let track = numbered(&info, number);
        assert_eq!(
            facts(track).mkvmerge_mislabel,
            *mislabel,
            "{fourcc} {number}"
        );
    }
}

/// ffmpeg writes MJPEG into a MOV under a `jpeg` entry. Runs with
/// MKVToolNix in tools/. remuxkit's reader takes the track as `V_MJPEG`.
/// mkvmerge has no packetizer of it, and passes it through as
/// `V_QUICKTIME`. remuxkit's muxer takes the plain job, and the plan warns
/// of no passthrough
#[test]
fn an_mjpeg_mov_is_the_muxers_where_mkvmerge_would_pass_it_through() {
    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let picture = ["-f", "lavfi", "-i", "testsrc=size=64x64:rate=25:duration=1"];
    let args = [&picture[..], &["-c:v", "mjpeg"]].concat();
    let path = ffmpeg_to_file(dir.path(), "camera.mov", &args);
    let info = probed(&path);
    assert_eq!(common(&info.tracks[0]).codec_id.as_deref(), Some("V_MJPEG"));
    assert_eq!(facts(&info.tracks[0]).extraction, Mp4Answer::Served);
    let passed_through = Some(MkvmergeMislabel::QuickTimeVideo);
    assert_eq!(facts(&info.tracks[0]).mkvmerge_mislabel, passed_through);

    let output = dir.path().join("out.mkv");
    let (input_text, output_text) = (path.to_string_lossy(), output.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input_text]);
    let remuxed = probed(&output);
    let codec_id = common(&remuxed.tracks[0]).codec_id.as_deref();
    assert_eq!(codec_id, Some("V_QUICKTIME"));
    let spec = RemuxSpec::keeping_all(&info, &path, &output);
    assert!(muxes(&spec, std::slice::from_ref(&info)));
    let warned = warnings(&spec, &plan_context(&info));
    let mislabelled = |w: &Warning| matches!(w, Warning::Mp4TrackMislabelled { .. });
    assert!(!warned.iter().any(mislabelled), "{warned:?}");
}

/// mkvmerge reads no QuickTime text, and leaves the track out of the
/// output. ffprobe shows it as subtitles. remuxkit's reader serves it as
/// `S_TEXT/UTF8`. remuxkit's muxer takes the plain job: the plan warns of
/// no track left out, and verify looks for the track
#[test]
fn a_kept_quicktime_text_track_is_the_muxers_where_mkvmerge_would_leave_it_out() {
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
    assert_eq!(common(text).codec_id.as_deref(), Some("S_TEXT/UTF8"));
    assert_eq!(facts(text).extraction, Mp4Answer::Served);
    let unread = Some(UnreadByMkvmerge::QuickTimeText);
    assert_eq!(facts(text).unread_by_mkvmerge, unread);

    let spec = RemuxSpec::keeping_all(&info, &path, dir.path().join("out.mkv"));
    assert!(muxes(&spec, std::slice::from_ref(&info)));
    let left_out: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .collect();
    assert_eq!(left_out, []);

    let Some(mkvmerge) = dev_tool("mkvmerge") else {
        return;
    };
    let output = dir.path().join("out.mkv");
    let (output_text, input) = (output.to_string_lossy(), path.to_string_lossy());
    run_mkvmerge(&mkvmerge, &["-q", "-o", &output_text, &input]);
    assert_eq!(muxkit::identify(&output).unwrap().tracks.len(), 1);
    // verify looks for the track, which mkvmerge's output lacks
    let remuxed = probed(&output);
    let found = crate::ops::remux::verify(&spec, &plan_context(&info), &remuxed, &[]);
    assert!(found.iter().any(|d| d.field == "track count"), "{found:?}");
}

/// mkvmerge reads the sizes of `stsz` alone. It reads no sample of a track
/// whose sizes are in `stz2`, which the reader reads. The plan warns of
/// such a kept track. A TrueHD track of such sizes has the mislabel of its
/// entry, and goes through its scratch file
#[test]
fn a_kept_track_of_compact_sample_sizes_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let sound = |n: u8| Mp4Sample::new(&[n; 8], 1024);
    let compact = |track_id, entry| {
        let mut track = Mp4Track::new(track_id, b"soun", entry, 48000, (0..3).map(sound).collect());
        track.compact_sizes = Some(8);
        track
    };
    let truehd = sound_entry(b"mlpa", 0, 2, 16, 48000, &[]);
    let tracks = vec![hevc_track(&[IDR]), compact(2, aac()), compact(3, truehd)];
    let info = probed_mp4(dir.path(), tracks);

    let unread = Some(UnreadByMkvmerge::CompactSampleSizes);
    let audio = numbered(&info, 2);
    assert_eq!(common(audio).codec_id.as_deref(), Some("A_AAC"));
    assert_eq!(facts(audio).unread_by_mkvmerge, unread);
    assert_eq!(facts(audio).extraction, Mp4Answer::Served);
    assert_eq!(facts(audio).mkvmerge_mislabel, None);
    let truehd = numbered(&info, 3);
    assert_eq!(common(truehd).codec_id.as_deref(), Some("A_TRUEHD"));
    assert_eq!(facts(truehd).unread_by_mkvmerge, unread);
    let passed_through = Some(MkvmergeMislabel::QuickTimeAudio);
    assert_eq!(facts(truehd).mkvmerge_mislabel, passed_through);

    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");
    let left_out: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .collect();
    let compact_track = Warning::Mp4TrackLeftOut {
        track: TrackRef::input(1),
        kind: TrackKind::Audio,
        unread: UnreadByMkvmerge::CompactSampleSizes,
    };
    assert_eq!(left_out, [compact_track]);
}

/// A QuickTime text track whose sizes are in `stz2` is named by its sizes,
/// as a track of any other entry of such sizes is. Its job keeps mkvmerge,
/// which reads no `stz2` (`r_qtmp4.cpp:1280-1305`), and the plan warns that
/// mkvmerge leaves the track out
#[test]
fn a_quicktime_text_track_of_compact_sample_sizes_is_named_by_its_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let cues = [timed_text_sample("One", &[]), timed_text_sample("Two", &[])];
    let cues = cues.iter().map(|cue| Mp4Sample::new(cue, 30)).collect();
    let mut text = Mp4Track::new(2, b"text", sample_entry(b"text", &[], &[]), 1000, cues);
    text.compact_sizes = Some(8);
    let info = probed_mp4(dir.path(), vec![hevc_track(&[IDR]), text]);

    let unread = UnreadByMkvmerge::CompactSampleSizes;
    assert_eq!(facts(numbered(&info, 2)).unread_by_mkvmerge, Some(unread));
    let spec = RemuxSpec::keeping_all(&info, "in.mp4", "out.mkv");
    assert!(!muxes(&spec, std::slice::from_ref(&info)));
    let left_out: Vec<Warning> = (warnings(&spec, &plan_context(&info)).into_iter())
        .filter(|w| matches!(w, Warning::Mp4TrackLeftOut { .. }))
        .collect();
    let text_left_out = Warning::Mp4TrackLeftOut {
        track: TrackRef::input(1),
        kind: TrackKind::Subtitle,
        unread,
    };
    assert_eq!(left_out, [text_left_out]);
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
    assert_eq!(muxkit::identify(&output).unwrap().tracks.len(), 1);
}
