use std::path::{Path, PathBuf};

use super::tests::{render, run_clean, whole_job_tools};
use super::{Step, compile, graph, remux};
use crate::job::Divergence;
use crate::probe::{
    self, MediaInfo, MkvmergeMislabel, Mp4Answer, Mp4Facts, Mp4Refusal, Track, TrackKind,
    UnreadByMkvmerge,
};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Edit, Extraction, Intents, RemuxSpec, SpecError,
    TrackFlag, TrackRef, TrackSync, TrackTransform,
};
use crate::testing::{
    self, audio, ffmpeg_to_file, info, matroska_info, mp4_extraction_facts, plan_context,
    run_mkvmerge, run_tool, subtitle, video,
};
use crate::tools::Tools;
use crate::warnings::{Warning, warnings};

const MP4_FORMAT: &str = "mov,mp4,m4a,3gp,3g2,mj2";

const QUICKTIME: Option<MkvmergeMislabel> = Some(MkvmergeMislabel::QuickTimeAudio);

const UNSWAPPED: Option<MkvmergeMislabel> = Some(MkvmergeMislabel::UnswappedBigEndian);

const SIGNED: Option<MkvmergeMislabel> = Some(MkvmergeMislabel::SignedAsUnsigned);

/// The audio of `mp4_of`
const AUDIO: TrackRef = TrackRef::input(1);

/// The scratch file of the audio of `mp4_of` when it is PCM
const SCRATCH_WAV: &str = "out.mkv.remuxkit-tmp.0.1.wav";

/// The probe of an MP4 file of `tracks`. The reader starts the track at
/// each place at the nanoseconds of that place in `starts`, and reads each
/// track's samples. The audio track at index 1 is of `codec_id`, which
/// mkvmerge would write as `mislabel`
fn mp4_of(
    tracks: Vec<Track>,
    starts: &[i64],
    codec_id: &str,
    mislabel: Option<MkvmergeMislabel>,
) -> MediaInfo {
    let mut probe = info(tracks);
    probe.container.format = Some(MP4_FORMAT.to_owned());
    for (track, &start) in probe.tracks.iter_mut().zip(starts) {
        let common = track.common_mut().unwrap();
        common.number = Some(u64::from(common.index) + 1);
        common.mp4 = Some(Mp4Facts {
            start_nanos: Some(start),
            first_block_nanos: Some(start),
            ..mp4_extraction_facts(Mp4Answer::Served)
        });
    }

    let common = probe.tracks[1].common_mut().unwrap();
    common.codec_id = Some(codec_id.to_owned());
    if let Some(facts) = &mut common.mp4 {
        facts.mkvmerge_mislabel = mislabel;
    }

    probe
}

/// The probe of an MP4 file of a video at 0 and an audio track of
/// `codec_id`, which mkvmerge would write as `mislabel`. The reader starts
/// the audio at 500 ms, behind an empty edit
fn late_audio(codec_id: &str, mislabel: Option<MkvmergeMislabel>) -> MediaInfo {
    mp4_of(
        vec![video(0), audio(1)],
        &[0, 500_000_000],
        codec_id,
        mislabel,
    )
}

/// The facts of the track at `index` of `probe`
fn facts_mut(probe: &mut MediaInfo, index: usize) -> &mut Mp4Facts {
    let common = probe.tracks[index].common_mut().unwrap();

    common.mp4.as_mut().unwrap()
}

/// The job that keeps every track of `probe`, from `in.mp4` into `out.mkv`
fn keeping_all(probe: &MediaInfo) -> RemuxSpec {
    RemuxSpec::keeping_all(probe, "in.mp4", "out.mkv")
}

/// The job of `keeping_all` with the audio encoded to FLAC
fn encoding_the_audio(probe: &MediaInfo) -> RemuxSpec {
    encoding(probe, AUDIO)
}

/// `probe` with its video, track 0, without a track_ID. remuxkit's muxer
/// takes an MP4 file's track by its track_ID, so a job that keeps the
/// video is mkvmerge's
fn on_mkvmerges_route(probe: &MediaInfo) -> MediaInfo {
    let mut probe = probe.clone();
    probe.tracks[0].common_mut().unwrap().number = None;

    probe
}

/// The job of `keeping_all` with the audio track `track` encoded to FLAC
fn encoding(probe: &MediaInfo, track: TrackRef) -> RemuxSpec {
    let mut encoded = keeping_all(probe);
    let flac = AudioEncode {
        codec: AudioCodec::Flac,
        bitrate_kbps: None,
        downmix: None,
    };
    encoded.transforms = vec![TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            encode: Some(flac),
            sync: None,
        }),
    }];

    encoded
}

/// The steps of the job of `spec` on `probe`, each as `render` writes it
fn steps(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));

    render(&graph).lines().map(str::to_owned).collect()
}

/// mkvmerge's arguments of the job of `spec` on `probe`
fn remux_args(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<String> {
    let graph = compile(spec, &plan_context(probe), graph::anchor(spec));
    let order = graph.order().unwrap();
    let args = order.iter().find_map(|&node| match &graph[node].step {
        Step::Remux { args } => Some(args),
        _ => None,
    });

    (args.expect("a remux").iter())
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// The value of `option` in `args`, each time it is given
fn values<'a>(args: &'a [String], option: &str) -> Vec<&'a str> {
    (args.windows(2))
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].as_str())
        .collect()
}

/// mkvmerge reads the scratch file in the audio's place, 500 ms after the
/// video. It gives the track the flags it gives its copy of the MP4's
#[test]
fn a_truehd_track_of_an_mp4_is_muxed_from_the_scratch_file_the_reader_writes() {
    let probe = late_audio("A_TRUEHD", QUICKTIME);
    let spec = keeping_all(&probe);
    let scratch = "out.mkv.remuxkit-tmp.0.1.thd";

    assert_eq!(
        steps(&spec, &probe)[0],
        format!("extract (remuxkit): in.mp4 tracks 2:{scratch}")
    );
    assert_eq!(
        remux_args(&spec, &probe),
        [
            "--output",
            "out.mkv",
            // the file's own input
            "--video-tracks",
            "0",
            "--no-audio",
            "--no-subtitles",
            "--no-attachments",
            "in.mp4",
            // the scratch file
            "--no-video",
            "--audio-tracks",
            "0",
            "--no-subtitles",
            "--no-chapters",
            "--no-attachments",
            "--no-global-tags",
            "--sync",
            "0:500",
            scratch,
            "--track-order",
            "0:0,1:0",
        ]
    );
}

/// The plan shows the scratch file's extraction as a step. The output's
/// track is the source's, so no change and no warning shows
#[test]
fn the_plan_of_a_relabelled_track_shows_its_extraction_and_no_change() {
    let probe = late_audio("A_TRUEHD", QUICKTIME);
    let spec = keeping_all(&probe);

    let plan = crate::plan::plan(&spec, &plan_context(&probe));
    assert_eq!((plan.changes, plan.errors), (Vec::new(), Vec::new()));
    assert_eq!(plan.warnings, Vec::new());
    let steps: Vec<&str> = (plan.steps.iter())
        .map(|step| step.title.as_str())
        .collect();
    assert_eq!(steps, ["extract", "remux"]);
}

/// TrueHD goes to a `.thd` file, PCM to a `.wav` file, whatever the byte
/// order or the sign of its samples
#[test]
fn each_track_mkvmerge_would_mislabel_goes_through_a_scratch_file() {
    let cases = [
        ("A_PCM/INT/LIT", QUICKTIME),
        ("A_PCM/INT/LIT", SIGNED),
        ("A_PCM/INT/LIT", UNSWAPPED),
        ("A_PCM/FLOAT/IEEE", QUICKTIME),
        ("A_PCM/FLOAT/IEEE", UNSWAPPED),
    ];
    for (codec_id, mislabel) in cases {
        let probe = late_audio(codec_id, mislabel);
        let spec = keeping_all(&probe);

        assert_eq!(
            steps(&spec, &probe)[0],
            format!("extract (remuxkit): in.mp4 tracks 2:{SCRATCH_WAV}"),
            "{codec_id}"
        );
        let args = remux_args(&spec, &probe);
        assert_eq!(values(&args, "--sync"), ["0:500"], "{codec_id}");
        assert_eq!(args.iter().filter(|arg| *arg == SCRATCH_WAV).count(), 1);
    }
}

/// mkvmerge reads no track whose sample sizes are in `stz2`. A TrueHD
/// track of such sizes goes through its scratch file as a TrueHD track of
/// `stsz` sizes does, behind the video or ahead of it. It is not left out,
/// and the plan warns of nothing
#[test]
fn a_relabelled_track_of_compact_sample_sizes_keeps_its_scratch_file() {
    for starts in [[0, 500_000_000], [500_000_000, 0]] {
        let of_stsz = mp4_of(vec![video(0), audio(1)], &starts, "A_TRUEHD", QUICKTIME);
        let mut compact = of_stsz.clone();
        let unread = Some(UnreadByMkvmerge::CompactSampleSizes);
        facts_mut(&mut compact, 1).unread_by_mkvmerge = unread;
        let (spec, compact_spec) = (keeping_all(&of_stsz), keeping_all(&compact));

        assert_eq!(steps(&compact_spec, &compact), steps(&spec, &of_stsz));
        let args = remux_args(&compact_spec, &compact);
        assert_eq!(args, remux_args(&spec, &of_stsz), "{starts:?}");
        assert_eq!(warnings(&compact_spec, &plan_context(&compact)), []);
    }
}

/// mkvmerge reads no QuickTime text, and no track whose sample sizes are
/// in `stz2`. The plan warns of such a kept track and does not ask mkvmerge
/// for it. Verify does not look for it. An encode of the track is ffmpeg's,
/// and is kept
#[test]
fn a_kept_track_mkvmerge_does_not_read_is_left_out_of_its_arguments_and_of_verify() {
    let mut probe = mp4_of(
        vec![video(0), audio(1), subtitle(2)],
        &[0, 0, 0],
        "A_AAC",
        None,
    );
    let compact = Some(UnreadByMkvmerge::CompactSampleSizes);
    facts_mut(&mut probe, 1).unread_by_mkvmerge = compact;
    facts_mut(&mut probe, 2).unread_by_mkvmerge = Some(UnreadByMkvmerge::QuickTimeText);
    let spec = keeping_all(&probe);

    let args = remux_args(&spec, &probe);
    assert_eq!(values(&args, "--video-tracks"), ["0"]);
    assert_eq!(values(&args, "--audio-tracks"), Vec::<&str>::new());
    assert_eq!(values(&args, "--subtitle-tracks"), Vec::<&str>::new());
    let left_out = |w: &&Warning| matches!(w, Warning::Mp4TrackLeftOut { .. });
    let warned = warnings(&spec, &plan_context(&probe));
    assert_eq!(warned.iter().filter(left_out).count(), 2, "{warned:?}");
    let found = |output: &MediaInfo| remux::verify(&spec, &plan_context(&probe), output, &[]);
    assert_eq!(found(&matroska_info(vec![video(0)])), Vec::new());

    // the encode reads the audio through ffmpeg
    let encoded = encoding_the_audio(&probe);
    let args = remux_args(&encoded, &probe);
    assert_eq!(values(&args, "--audio-tracks"), ["0"]);
    let warned = warnings(&encoded, &plan_context(&probe));
    assert_eq!(warned.iter().filter(left_out).count(), 1, "{warned:?}");
}

/// `sowt`, `twos` and `lpcm` as mkvmerge reads them, and AC-3: a track
/// mkvmerge writes right has no scratch file. remuxkit's muxer writes the
/// job that keeps it as it is, and mkvmerge copies it from its file beside
/// another track's encode
#[test]
fn a_track_mkvmerge_writes_right_is_copied_from_its_file() {
    for codec_id in ["A_PCM/INT/LIT", "A_PCM/FLOAT/IEEE", "A_AC3"] {
        let probe = late_audio(codec_id, None);
        let spec = keeping_all(&probe);

        let steps = steps(&spec, &probe);
        assert_eq!(steps.len(), 1, "{codec_id}: {steps:?}");
        assert!(steps[0].starts_with("remux (remuxkit)"), "{codec_id}");

        // the same audio twice, the first encoded, in mkvmerge's job
        let two = mp4_of(
            vec![video(0), audio(1), audio(2)],
            &[0, 0, 0],
            codec_id,
            None,
        );
        let mut two = (two, codec_id.to_owned());
        two.0.tracks[2].common_mut().unwrap().codec_id = Some(two.1.clone());
        let spec = encoding_the_audio(&two.0);
        // the copy of the MP4's own track, then the encode's scratch file
        let args = remux_args(&spec, &on_mkvmerges_route(&two.0));
        assert_eq!(values(&args, "--audio-tracks"), ["2", "0"], "{codec_id}");
        let scratch = |arg: &&String| arg.ends_with(".wav") || arg.ends_with(".thd");
        assert_eq!(args.iter().filter(scratch).count(), 0, "{codec_id}");
    }
}

/// The move of a file is the move of every track the job keeps of it. A
/// track read from a scratch file is placed by it too
#[test]
fn a_scratch_track_lands_where_the_move_of_the_whole_file_puts_it() {
    // the audio starts first, 1024 samples before 0. Its scratch file
    // starts at 0. The video alone in its input is moved by the audio's
    // start
    let probe = mp4_of(
        vec![video(0), audio(1)],
        &[0, -21_333_333],
        "A_TRUEHD",
        QUICKTIME,
    );
    let args = remux_args(&keeping_all(&probe), &probe);
    assert_eq!(values(&args, "--sync"), ["0:21"]);

    // the video starts first, 83.4 ms before 0. The audio's 500 ms are
    // moved by it, to the nearest millisecond
    let probe = mp4_of(
        vec![video(0), audio(1)],
        &[-83_416_666, 500_000_000],
        "A_TRUEHD",
        QUICKTIME,
    );
    let args = remux_args(&keeping_all(&probe), &probe);
    assert_eq!(values(&args, "--sync"), ["0:583"]);
}

/// The track keeps the name, the language and the flags the spec sets, its
/// own sync, and its place in the order. The video beside the subtitles is
/// read alone, as a third input
#[test]
fn a_track_read_from_a_scratch_file_keeps_its_options_and_its_place() {
    let probe = mp4_of(
        vec![video(0), audio(1), subtitle(2)],
        &[0, 500_000_000, 0],
        "A_PCM/INT/LIT",
        UNSWAPPED,
    );
    let mut spec = keeping_all(&probe);
    spec.select_tracks(&[AUDIO, TrackRef::input(0), TrackRef::input(2)])
        .unwrap();
    let sound = &mut spec.tracks[0];
    sound.name = Edit::Set("Score".to_owned());
    sound.language = Some("de".to_owned());
    sound.commentary = Some(true);
    spec.transforms = vec![TrackTransform {
        track: AUDIO,
        intents: Intents::of(TrackKind::Audio).with_sync(Some(TrackSync {
            shift_ms: -80,
            stretch: None,
        })),
    }];

    let args = remux_args(&spec, &probe);
    assert_eq!(values(&args, "--sync"), ["0:420"]);
    assert_eq!(values(&args, "--track-name"), ["0:Score"]);
    assert_eq!(values(&args, "--language"), ["0:de"]);
    assert_eq!(values(&args, "--commentary-flag"), ["0:1"]);
    assert_eq!(values(&args, "--default-track-flag"), Vec::<&str>::new());
    assert_eq!(values(&args, "--track-order"), ["1:0,2:0,0:2"]);
}

/// The language and the name mkvmerge would copy from the MP4 go on the
/// command line. The flags stay mkvmerge's
#[test]
fn the_language_and_name_of_the_mp4_go_on_the_command_line() {
    let mut probe = late_audio("A_PCM/INT/LIT", UNSWAPPED);
    let common = probe.tracks[1].common_mut().unwrap();
    (common.language, common.title) = (Some("eng".to_owned()), Some("Mix".to_owned()));
    common.default = true;

    let args = remux_args(&keeping_all(&probe), &probe);
    assert_eq!(values(&args, "--language"), ["0:eng"]);
    assert_eq!(values(&args, "--track-name"), ["0:Mix"]);
    assert_eq!(values(&args, "--default-track-flag"), Vec::<&str>::new());
}

/// An encode reads the track with ffmpeg. A track the reader does not
/// extract stays mkvmerge's copy, as before. So does a track the output
/// does not keep
#[test]
fn a_track_the_reader_does_not_extract_for_the_output_is_left_to_mkvmerge() {
    let probe = late_audio("A_TRUEHD", QUICKTIME);
    let steps_of_encode = steps(&encoding_the_audio(&probe), &probe);
    assert!(
        (steps_of_encode.iter()).all(|step| !step.contains(".thd")),
        "{steps_of_encode:?}"
    );

    let mut untimed = probe.clone();
    facts_mut(&mut untimed, 1).extraction = Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1);
    assert_eq!(steps(&keeping_all(&untimed), &untimed).len(), 1);

    let mut video_alone = keeping_all(&probe);
    video_alone.select_tracks(&[TrackRef::input(0)]).unwrap();
    assert_eq!(steps(&video_alone, &probe).len(), 1);
}

/// mkvmerge reads no WAV or TrueHD file of no samples. It leaves an MP4
/// track of none out
#[test]
fn a_track_the_reader_keeps_no_block_of_is_left_to_mkvmerge() {
    let mut empty = late_audio("A_TRUEHD", QUICKTIME);
    facts_mut(&mut empty, 1).first_block_nanos = None;
    assert_eq!(steps(&keeping_all(&empty), &empty).len(), 1);

    let mut no_samples = late_audio("A_PCM/INT/LIT", UNSWAPPED);
    no_samples.tracks[1].common_mut().unwrap().frames = Some(0);
    assert_eq!(steps(&keeping_all(&no_samples), &no_samples).len(), 1);
}

/// Validation refuses the spec. The scratch file is named once
#[test]
fn a_relabelled_track_kept_twice_is_refused() {
    let probe = late_audio("A_TRUEHD", QUICKTIME);
    let mut spec = keeping_all(&probe);
    spec.tracks.push(spec.tracks[1].clone());

    let plan = crate::plan::plan(&spec, &plan_context(&probe));
    let twice = SpecError::DuplicateTrack { track: AUDIO };
    assert!(plan.errors.contains(&twice), "{:?}", plan.errors);
}

/// One read of the file writes the user's extraction and the scratch file
#[test]
fn an_extraction_of_a_relabelled_track_shares_the_read_of_its_file() {
    let probe = late_audio("A_PCM/FLOAT/IEEE", QUICKTIME);
    let mut spec = keeping_all(&probe);
    spec.extracts.push(Extraction::Track {
        track: AUDIO,
        path: "sound.wav".into(),
    });

    let steps = steps(&spec, &probe);
    assert_eq!(
        steps[0],
        format!("extract (remuxkit): in.mp4 tracks 2:sound.wav 2:{SCRATCH_WAV}")
    );
    assert_eq!(steps.len(), 2, "{steps:?}");
}

/// mkvmerge carries the MP4's disabled mark onto its copy. The track of a
/// scratch file gets it on the command line: an encode's too
#[test]
fn a_disabled_mp4_track_read_from_a_scratch_file_stays_disabled() {
    let mut probe = late_audio("A_TRUEHD", QUICKTIME);
    facts_mut(&mut probe, 1).enabled = false;

    let args = remux_args(&keeping_all(&probe), &probe);
    assert_eq!(values(&args, "--track-enabled-flag"), ["0:0"]);
    let args = remux_args(&encoding_the_audio(&probe), &on_mkvmerges_route(&probe));
    assert_eq!(values(&args, "--track-enabled-flag"), ["0:0"]);

    // mkvmerge's own copy is disabled already: here the video's, beside
    // the audio's encode
    let mut copied = late_audio("A_AC3", None);
    facts_mut(&mut copied, 0).enabled = false;
    let args = remux_args(&encoding_the_audio(&copied), &on_mkvmerges_route(&copied));
    assert_eq!(values(&args, "--track-enabled-flag"), Vec::<&str>::new());
}

/// mkvmerge would give an unnamed track the name of a named track of its
/// MP4 input. An empty name keeps it unnamed. The video, read alone in an
/// input of its own, has no name to borrow. The job encodes a third audio
/// track, and its video has no track_ID, which makes it mkvmerge's
#[test]
fn a_track_of_an_mp4_without_a_name_borrows_none() {
    let three_dubs = || {
        mp4_of(
            vec![video(0), audio(1), audio(2), audio(3)],
            &[0, 0, 0, 0],
            "A_AAC",
            None,
        )
    };
    let mut probe = three_dubs();
    probe.tracks[1].common_mut().unwrap().title = Some("Main".to_owned());
    let on_mkvmerges = on_mkvmerges_route(&probe);
    let args = remux_args(&encoding(&probe, TrackRef::input(3)), &on_mkvmerges);
    assert_eq!(values(&args, "--track-name"), ["2:"]);

    let unnamed = three_dubs();
    let on_mkvmerges = on_mkvmerges_route(&unnamed);
    let args = remux_args(&encoding(&unnamed, TrackRef::input(3)), &on_mkvmerges);
    assert_eq!(values(&args, "--track-name"), Vec::<&str>::new());
}

/// mkvmerge writes the copy of a track the reader does not extract as
/// `A_QUICKTIME`, or as `V_QUICKTIME` for Dolby Vision AVC. The plan says
/// so, but not of a track the output encodes or relabels
#[test]
fn a_track_mkvmerge_writes_mislabelled_is_warned_of() {
    let mut probe = late_audio("A_TRUEHD", QUICKTIME);
    facts_mut(&mut probe, 1).extraction = Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1);
    probe.tracks[0].common_mut().unwrap().codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
    facts_mut(&mut probe, 0).mkvmerge_mislabel = Some(MkvmergeMislabel::QuickTimeVideo);
    facts_mut(&mut probe, 0).extraction = Mp4Answer::Refused(Mp4Refusal::NoTrack);
    let mislabelled = |spec: &RemuxSpec, probe: &MediaInfo| -> Vec<Warning> {
        let found = warnings(spec, &plan_context(probe));
        let mislabels = found.into_iter().filter(|warning| {
            matches!(
                warning,
                Warning::Mp4TrackMislabelled { .. } | Warning::Mp4TrackPlacedByFfprobe { .. }
            )
        });

        mislabels.collect()
    };

    let video = Warning::Mp4TrackMislabelled {
        track: TrackRef::input(0),
        kind: TrackKind::Video,
        mislabel: MkvmergeMislabel::QuickTimeVideo,
    };
    let audio = Warning::Mp4TrackMislabelled {
        track: AUDIO,
        kind: TrackKind::Audio,
        mislabel: MkvmergeMislabel::QuickTimeAudio,
    };
    assert_eq!(
        mislabelled(&keeping_all(&probe), &probe),
        [video.clone(), audio]
    );
    assert_eq!(mislabelled(&encoding_the_audio(&probe), &probe), [video]);

    let relabelled = late_audio("A_TRUEHD", QUICKTIME);
    assert_eq!(
        mislabelled(&keeping_all(&relabelled), &relabelled),
        Vec::new()
    );
}

/// When the reader does not time the video, the move of the file is
/// ffprobe's. The scratch track is placed by it
#[test]
fn a_scratch_track_placed_by_ffprobe_starts_is_warned_of() {
    let mut probe = late_audio("A_TRUEHD", QUICKTIME);
    *facts_mut(&mut probe, 0) = Mp4Facts::refused(Mp4Refusal::NotHevcOrAv1);

    let found = warnings(&keeping_all(&probe), &plan_context(&probe));
    let placed = Warning::Mp4TrackPlacedByFfprobe {
        track: AUDIO,
        kind: TrackKind::Audio,
    };
    assert!(found.contains(&placed), "{found:?}");
}

/// A divergence of the track at `position` of the output
fn diverged(position: usize, field: &str, expected: &str, actual: &str) -> Divergence {
    Divergence {
        track: Some(position),
        field: field.to_owned(),
        expected: expected.to_owned(),
        actual: actual.to_owned(),
    }
}

/// The output's track of a relabelled audio track of 24-bit big-endian
/// PCM: `codec_id` and ffprobe's `codec`, `channels` and `bits`. The video
/// starts at 0 and the audio at `start`
fn written_pcm(codec_id: &str, codec: &str, channels: u32, bits: u8, start: f64) -> MediaInfo {
    let mut output = matroska_info(vec![video(0), audio(1)]);
    output.tracks[0].common_mut().unwrap().start_secs = Some(0.0);
    let Track::Audio(sound) = &mut output.tracks[1] else {
        unreachable!("the second track is audio")
    };
    sound.common.codec_id = Some(codec_id.to_owned());
    sound.common.codec = codec.to_owned();
    sound.common.start_secs = Some(start);
    (sound.channels, sound.sample_rate, sound.bit_depth) =
        (Some(channels), Some(48_000), Some(bits));

    output
}

/// Verify expects the CodecID mkvmerge writes of a WAV file, and the
/// source's samples in little-endian order. It expects the track where
/// mkvmerge would start its copy, 500 ms after the video
#[test]
fn verify_expects_the_track_mkvmerge_writes_of_the_scratch_file() {
    let mut probe = late_audio("A_PCM/INT/LIT", UNSWAPPED);
    let Track::Audio(sound) = &mut probe.tracks[1] else {
        unreachable!("the second track is audio")
    };
    sound.common.codec = "pcm_s24be".to_owned();
    (sound.channels, sound.sample_rate, sound.bit_depth) = (Some(2), Some(48_000), Some(24));
    let spec = keeping_all(&probe);
    let found = |output: &MediaInfo| remux::verify(&spec, &plan_context(&probe), output, &[]);

    let clean = written_pcm("A_PCM/INT/LIT", "pcm_s24le", 2, 24, 0.5);
    assert_eq!(found(&clean), Vec::new());
    assert_eq!(
        found(&written_pcm("A_QUICKTIME", "pcm_s24le", 2, 24, 0.5)),
        [diverged(1, "codec", "A_PCM/INT/LIT", "A_QUICKTIME")]
    );
    assert_eq!(
        found(&written_pcm("A_PCM/INT/LIT", "pcm_s16le", 6, 16, 0.5)),
        [
            diverged(1, "codec", "pcm_s24le", "pcm_s16le"),
            diverged(1, "channels", "2", "6"),
            diverged(1, "bit depth", "24", "16"),
        ]
    );
    assert_eq!(
        found(&written_pcm("A_PCM/INT/LIT", "pcm_s24le", 2, 24, 0.479)),
        [diverged(1, "start", "0.500 s", "0.479 s")]
    );
}

/// The output of `probe` read by mkvmerge, with its video written as
/// `video_codec_id` and its audio as `audio_codec_id`
fn written_as(video_codec_id: &str, audio_codec_id: &str) -> MediaInfo {
    let mut output = matroska_info(vec![video(0), audio(1)]);
    output.tracks[0].common_mut().unwrap().codec_id = Some(video_codec_id.to_owned());
    output.tracks[1].common_mut().unwrap().codec_id = Some(audio_codec_id.to_owned());

    output
}

/// Verify fails a track mkvmerge passed through as QuickTime when the plan
/// did not warn of it. A source track of that CodecID passes
#[test]
fn verify_fails_a_track_passed_through_as_quicktime_unexpectedly() {
    let mut probe = late_audio("A_AC3", None);
    probe.tracks[0].common_mut().unwrap().codec_id = Some("V_MPEG4/ISO/AVC".to_owned());
    let spec = keeping_all(&probe);
    let found = |output: &MediaInfo| remux::verify(&spec, &plan_context(&probe), output, &[]);

    assert_eq!(
        found(&written_as("V_QUICKTIME", "A_AC3")),
        [diverged(0, "codec", "V_MPEG4/ISO/AVC", "V_QUICKTIME")]
    );
    assert_eq!(
        found(&written_as("V_MPEG4/ISO/AVC", "A_QUICKTIME")),
        [diverged(1, "codec", "A_AC3", "A_QUICKTIME")]
    );

    let mut passed_through = matroska_info(vec![video(0), audio(1)]);
    passed_through.tracks[0].common_mut().unwrap().codec_id = Some("V_QUICKTIME".to_owned());
    let spec = RemuxSpec::keeping_all(&passed_through, "in.mkv", "out.mkv");
    let context = plan_context(&passed_through);
    assert_eq!(
        remux::verify(&spec, &context, &passed_through, &[]),
        Vec::new()
    );
}

/// Verify accepts the passthrough the plan warned of: a copy as
/// `V_QUICKTIME` of a Dolby Vision AV1 track the reader does not extract,
/// and an audio entry mkvmerge has no packetizer of as `A_QUICKTIME`. A
/// passthrough of the other kind is unexpected
#[test]
fn verify_accepts_a_passthrough_the_plan_warned_of() {
    let mut probe = late_audio("A_AC3", None);
    probe.tracks[0].common_mut().unwrap().codec_id = Some("V_AV1".to_owned());
    facts_mut(&mut probe, 0).mkvmerge_mislabel = Some(MkvmergeMislabel::QuickTimeVideo);
    facts_mut(&mut probe, 0).extraction = Mp4Answer::Refused(Mp4Refusal::NoTrack);
    let audio = probe.tracks[1].common_mut().unwrap();
    audio.codec_id = None;
    audio.mp4.as_mut().unwrap().mkvmerge_mislabel = QUICKTIME;
    let spec = keeping_all(&probe);
    let found = |output: &MediaInfo| remux::verify(&spec, &plan_context(&probe), output, &[]);

    let warned = warnings(&spec, &plan_context(&probe));
    let mislabelled = |w: &&Warning| matches!(w, Warning::Mp4TrackMislabelled { .. });
    assert_eq!(warned.iter().filter(mislabelled).count(), 2, "{warned:?}");
    assert_eq!(found(&written_as("V_QUICKTIME", "A_QUICKTIME")), Vec::new());
    assert_eq!(
        found(&written_as("A_QUICKTIME", "A_QUICKTIME")),
        [diverged(0, "codec", "V_AV1", "A_QUICKTIME")]
    );
}

/// The channels and the rate of a tone
#[derive(Debug, Clone, Copy)]
struct Tone {
    channels: u32,
    rate: u32,
}

const STEREO_48_KHZ: Tone = Tone {
    channels: 2,
    rate: 48_000,
};

/// ffmpeg writes PCM of more than two channels, or above 48 kHz, into a
/// MOV as `lpcm`
const SIX_CHANNELS_96_KHZ: Tone = Tone {
    channels: 6,
    rate: 96_000,
};

/// ffmpeg's MP4 or MOV `name` in `dir` of 72 frames of video, a stereo tone
/// of AAC as ffmpeg primes it, and a tone of `codec` and `late` 500 ms late
fn beside_video_and_aac(dir: &Path, name: &str, codec: &str, late: Tone) -> PathBuf {
    let tone = |seconds: u32, rate: u32| {
        format!("sine=frequency=440:sample_rate={rate}:duration={seconds}")
    };
    let (aac_tone, late_tone) = (tone(3, 48_000), tone(2, late.rate));
    let channels = late.channels.to_string();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24",
        "-f",
        "lavfi",
        "-i",
        &aac_tone,
        "-itsoffset",
        "0.5",
        "-f",
        "lavfi",
        "-i",
        &late_tone,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-frames:v",
        "72",
        "-c:v",
        "mpeg4",
        "-ac:a:0",
        "2",
        "-ac:a:1",
        &channels,
        "-c:a:0",
        "aac",
        "-c:a:1",
        codec,
        "-strict",
        "experimental",
    ];

    ffmpeg_to_file(dir, name, &args)
}

/// The md5 of the samples of track `track` of `file`, decoded by the
/// linked ffmpeg
fn decoded_md5(file: &Path, track: usize) -> String {
    let (file, map) = (file.to_string_lossy(), format!("0:{track}"));
    let args = [
        "-v",
        "error",
        "-i",
        &file,
        "-map",
        &map,
        "-c:a",
        "pcm_f64le",
        "-f",
        "md5",
        "-",
    ];

    run_tool(&testing::ffmpeg(), &args).0
}

/// The flags, the language and the name of the track at index 2 of `info`
fn late_track_options(info: &MediaInfo) -> ([bool; 7], Option<String>, Option<String>) {
    let common = info.tracks[2].common().unwrap();
    let flags = TrackFlag::ALL.map(|flag| flag.of(common));

    (flags, common.language.clone(), common.title.clone())
}

/// Whether mkvmerge identifies each track of `file` as enabled
fn enabled_tracks(mkvmerge: &Path, file: &Path) -> Vec<bool> {
    let (identified, _) = run_mkvmerge(mkvmerge, &["-J", &file.to_string_lossy()]);
    let identified: serde_json::Value = serde_json::from_str(&identified).unwrap();
    let tracks = identified["tracks"].as_array().unwrap();

    (tracks.iter())
        .map(|track| track["properties"]["enabled_track"].as_bool().unwrap())
        .collect()
}

/// How long after the video each audio track of `file` starts, in seconds
async fn audio_after_video(tools: &Tools, file: &Path) -> Vec<f64> {
    let info = probe::probe_with(tools, file).await.unwrap();
    let mut starts = (info.selectable()).map(|(_, common)| common.start_secs.unwrap());
    let video = starts.next().unwrap();

    starts.map(|audio| audio - video).collect()
}

/// Runs with MKVToolNix in tools/. mkvmerge's plain remux of each file
/// writes its late audio as the probe says: as `A_QUICKTIME`, as
/// little-endian PCM it does not swap, or right. The job writes the track
/// under `written`, and its samples decode as the source's do. It starts
/// after the video where it starts in mkvmerge's plain remux, with the
/// flags, the language, the name and the enabled flag it has there. ffmpeg
/// marks the late track disabled. The job verifies clean.
///
/// remuxkit's muxer writes the job of a late track that mkvmerge writes
/// right, since the reader serves the MPEG-4 part 2 picture. It gives the
/// disabled track FlagDefault 0, where mkvmerge leaves it at 1, as the
/// plan's table of differences names
#[tokio::test]
async fn mislabelled_audio_of_an_mp4_is_remuxed_under_its_codec_and_in_place() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let (stereo, six) = (STEREO_48_KHZ, SIX_CHANNELS_96_KHZ);
    let (float, integer) = ("A_PCM/FLOAT/IEEE", "A_PCM/INT/LIT");
    let cases = [
        ("truehd.mp4", "truehd", stereo, QUICKTIME, "A_TRUEHD"),
        ("ipcm16.mp4", "pcm_s16le", stereo, QUICKTIME, integer),
        ("ipcm24.mp4", "pcm_s24le", stereo, QUICKTIME, integer),
        ("fpcm.mp4", "pcm_f32le", stereo, QUICKTIME, float),
        ("fl32.mov", "pcm_f32be", stereo, QUICKTIME, float),
        ("fl64.mov", "pcm_f64be", stereo, QUICKTIME, float),
        ("in32.mov", "pcm_s32be", stereo, QUICKTIME, integer),
        ("in24.mov", "pcm_s24be", stereo, UNSWAPPED, integer),
        ("lpcm-f32be.mov", "pcm_f32be", six, UNSWAPPED, float),
        ("in24le.mov", "pcm_s24le", stereo, None, integer),
        ("twos.mov", "pcm_s16be", stereo, None, integer),
        ("sowt.mov", "pcm_s16le", stereo, None, integer),
        ("lpcm-s24be.mov", "pcm_s24be", six, None, integer),
    ];
    for (name, codec, late, mislabel, written) in cases {
        let source = beside_video_and_aac(dir.path(), name, codec, late);
        let probe = probe::probe_with(&tools, &source).await.unwrap();
        let facts = probe.tracks[2].common().unwrap().mp4.unwrap();
        assert_eq!(facts.mkvmerge_mislabel, mislabel, "{name}");
        assert!(!facts.enabled, "{name}");
        let source_md5 = decoded_md5(&source, 2);

        let plain = dir.path().join(format!("{name}.plain.mkv"));
        let (source_text, plain_text) = (source.to_string_lossy(), plain.to_string_lossy());
        run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &plain_text, &source_text]);
        let by_mkvmerge = probe::probe_with(&tools, &plain).await.unwrap();
        let codec_id = by_mkvmerge.tracks[2].common().unwrap().codec_id.as_deref();
        match mislabel {
            Some(MkvmergeMislabel::QuickTimeAudio) => {
                assert_eq!(codec_id, Some("A_QUICKTIME"), "{name}");
            }
            Some(MkvmergeMislabel::UnswappedBigEndian) => {
                assert_eq!(codec_id, Some(written), "{name}");
                assert_ne!(decoded_md5(&plain, 2), source_md5, "{name}");
            }
            _ => {
                assert_eq!(codec_id, Some(written), "{name}");
                assert_eq!(decoded_md5(&plain, 2), source_md5, "{name}");
            }
        }

        let output = dir.path().join(format!("{name}.mkv"));
        let spec = RemuxSpec::keeping_all(&probe, &source, &output);
        run_clean(&tools, &spec).await;
        let remuxed = probe::probe_with(&tools, &output).await.unwrap();
        let codec_id = remuxed.tracks[2].common().unwrap().codec_id.as_deref();
        assert_eq!(codec_id, Some(written), "{name}");
        assert_eq!(decoded_md5(&output, 2), source_md5, "{name}");
        // the first flag is FlagDefault
        let mut expected = late_track_options(&by_mkvmerge);
        expected.0[0] &= mislabel.is_some();
        assert_eq!(late_track_options(&remuxed), expected, "{name}");
        assert_eq!(
            enabled_tracks(&tools.mkvmerge, &output),
            enabled_tracks(&tools.mkvmerge, &plain),
            "{name}"
        );

        let (ours, theirs) = (
            audio_after_video(&tools, &output).await,
            audio_after_video(&tools, &plain).await,
        );
        for (ours, theirs) in ours.iter().zip(&theirs) {
            assert!(
                (ours - theirs).abs() <= 0.001,
                "{name}: {ours} against {theirs}"
            );
        }
        assert!((ours[1] - 0.5).abs() <= 0.001, "{name}: {}", ours[1]);
    }
}

/// Runs with MKVToolNix in tools/. ffmpeg names the first audio track
/// alone. mkvmerge's plain remux names the second after it. The job's
/// output leaves it unnamed, as the source has it
#[tokio::test]
async fn an_unnamed_track_of_an_mp4_comes_out_unnamed() {
    let Some(tools) = whole_job_tools() else {
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=3",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=300:duration=3",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:a",
        "-frames:v",
        "72",
        "-c:v",
        "mpeg4",
        "-c:a",
        "aac",
        "-metadata:s:a:0",
        "title=Main",
    ];
    let source = ffmpeg_to_file(dir.path(), "named.mp4", &args);
    let probe = probe::probe_with(&tools, &source).await.unwrap();
    let names = |info: &MediaInfo| -> Vec<Option<String>> {
        let titles = info.selectable().map(|(_, common)| common.title.clone());
        titles.collect()
    };
    let main = Some("Main".to_owned());
    assert_eq!(names(&probe), [None, main.clone(), None]);

    let plain = dir.path().join("named.plain.mkv");
    let (source_text, plain_text) = (source.to_string_lossy(), plain.to_string_lossy());
    run_mkvmerge(&tools.mkvmerge, &["-q", "-o", &plain_text, &source_text]);
    let by_mkvmerge = probe::probe_with(&tools, &plain).await.unwrap();
    assert_eq!(names(&by_mkvmerge), [None, main.clone(), main.clone()]);

    let output = dir.path().join("named.mkv");
    run_clean(&tools, &RemuxSpec::keeping_all(&probe, &source, &output)).await;
    let remuxed = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(names(&remuxed), [None, main, None]);
}
