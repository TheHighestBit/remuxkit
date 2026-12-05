use std::path::{Path, PathBuf};

use super::Step;
use super::extract::nodes;
use super::tests::run_clean;
use crate::changes::changes;
use crate::extract::{SourceContainer, SourceExtraction};
use crate::mp4::{EntryRefusal, FourCc, Refusal};
use crate::probe::{
    self, LeftOut, MediaInfo, Mp4Answer, Mp4Facts, Mp4Refusal, Track, TrackKind, Uncarried,
};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, ExtractRef, Extraction, Intents, RemuxSpec,
    SpecError, SubtitleIntents, TrackRef, TrackSync, TrackTransform, VideoIntents,
};
use crate::testing::{
    attachment, audio, dev_tools, ffmpeg_to_file, info, mp4_extraction_facts, plan_context, probed,
    subtitle, svt_av1_encode, video,
};
use crate::warnings::{Warning, warnings};

const VIDEO: TrackRef = TrackRef::input(0);
const AUDIO: TrackRef = TrackRef::input(1);
const TEXT: TrackRef = TrackRef::input(2);

/// The move of a primed AAC's file: the AAC's 1024 samples of priming at
/// 48 kHz, which its edit list starts before 0
const PRIMING_NANOS: i64 = 21_333_333;

/// ffmpeg's MP4 of a second of HEVC, of AAC at 48 kHz as ffmpeg writes it
/// by default, and of two cues of timed text, written into `dir`. The
/// video's edit list starts at its first frame. The audio's leaves out the
/// AAC's priming
fn primed_with_text(dir: &Path) -> PathBuf {
    let cues = dir.join("cues.srt");
    let text = concat!(
        "1\n00:00:00,200 --> 00:00:00,600\nOne\n\n",
        "2\n00:00:00,700 --> 00:00:00,900\nTwo\n",
    );
    std::fs::write(&cues, text).unwrap();
    let cues = cues.to_string_lossy().into_owned();
    let args = [
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=128x72:rate=24000/1001",
        "-f",
        "lavfi",
        "-i",
        "sine=sample_rate=48000:duration=1",
        "-i",
        &cues,
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:s",
        "-frames:v",
        "24",
        "-c:v",
        "libx265",
        "-preset",
        "ultrafast",
        "-x265-params",
        "log-level=error",
        "-c:a",
        "aac",
        "-c:s",
        "mov_text",
    ];

    ffmpeg_to_file(dir, "primed.mp4", &args)
}

/// The extraction step of the tracks `spec` extracts from its input
fn extraction_step(spec: &RemuxSpec, probe: &MediaInfo) -> SourceExtraction {
    let found = nodes(spec, std::slice::from_ref(probe), 0, &[]);
    let [node] = &found[..] else {
        panic!("one step, got {}", found.len());
    };
    let Step::Extract(extraction) = &node.step else {
        panic!("the extraction in process");
    };

    (**extraction).clone()
}

#[test]
fn an_extracted_mp4_track_lines_up_with_the_tracks_the_output_keeps() {
    let dir = tempfile::tempdir().unwrap();
    let input = primed_with_text(dir.path());
    let probe = probed(&input);
    let srt = dir.path().join("primed.srt");
    let extracting = |destination| {
        let mut spec = RemuxSpec::keeping_all_to(&probe, &input, destination);
        spec.extracts = vec![Extraction::track(TEXT, &srt)];
        spec
    };
    let moved = |nanos| SourceContainer::Mp4 { moved_nanos: nanos };

    // the output's copies move by the primed AAC's start
    let beside = extracting(Destination::new_file(dir.path().join("out.mkv")));
    let extraction = extraction_step(&beside, &probe);
    assert_eq!(extraction.container, moved(PRIMING_NANOS));
    assert_eq!(
        extraction.tracks[0].number, 3,
        "the track_ID, ffmpeg's third"
    );

    // without the AAC, the output moves by none
    let mut without_audio = beside.clone();
    without_audio.select_tracks(&[VIDEO, TEXT]).unwrap();
    let extraction = extraction_step(&without_audio, &probe);
    assert_eq!(extraction.container, moved(0));

    // an extraction alone takes the move of every track
    let alone = extracting(Destination::Untouched);
    assert_eq!(
        extraction_step(&alone, &probe).container,
        moved(PRIMING_NANOS)
    );
    assert_eq!(alone.validate(&plan_context(&probe)), Ok(()));

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(run_clean(&dev_tools(), &alone));
    let written = std::fs::read_to_string(&srt).unwrap();
    let times: Vec<&str> = written.lines().filter(|l| l.contains("-->")).collect();
    assert_eq!(
        times,
        [
            "00:00:00,221 --> 00:00:00,621",
            "00:00:00,721 --> 00:00:00,921"
        ]
    );
}

/// Gives `track` the key `track_id` and the CodecID `codec_id`, with what
/// the reader says of it, `facts`
fn read_as(track: &mut Track, track_id: u64, codec_id: &str, facts: Mp4Facts) {
    let common = track.common_mut().unwrap();
    common.number = Some(track_id);
    common.codec_id = Some(codec_id.to_owned());
    common.mp4 = Some(facts);
}

/// The probe of an MP4 of HEVC, AC-3 and timed text. The reader serves
/// the extraction of the video and the audio, and gives the text `facts`
fn mp4_with_subtitles(facts: Mp4Facts) -> MediaInfo {
    let mut probe = info(vec![video(0), audio(1), subtitle(2)]);
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    let served = mp4_extraction_facts(Mp4Answer::Served);
    read_as(&mut probe.tracks[0], 1, "V_MPEGH/ISO/HEVC", served);
    read_as(&mut probe.tracks[1], 2, "A_AC3", served);
    read_as(&mut probe.tracks[2], 3, "S_TEXT/UTF8", facts);

    probe
}

/// The errors of a spec of `probe` that extracts `track` alone
fn extraction_errors(probe: &MediaInfo, track: TrackRef) -> Result<(), Vec<SpecError>> {
    let mut spec = RemuxSpec::keeping_all_to(probe, "in.mp4", Destination::Untouched);
    spec.extracts = vec![Extraction::track(track, format!("out.{}", track.id))];

    spec.validate(&plan_context(probe))
}

/// The refusals the warnings of `spec` name for the extraction of tracks
/// of `probe`
fn refused_extractions(spec: &RemuxSpec, probe: &MediaInfo) -> Vec<(TrackRef, Mp4Refusal)> {
    let found = warnings(spec, &plan_context(probe));

    (found.into_iter())
        .filter_map(|warning| match warning {
            Warning::Mp4ExtractionRefused { track, refusal, .. } => Some((track, refusal)),
            _ => None,
        })
        .collect()
}

#[test]
fn an_mp4_track_the_reader_refuses_is_refused_by_its_reason() {
    let encrypted = Mp4Refusal::Track(Refusal::Encrypted);
    let probe = mp4_with_subtitles(Mp4Facts::refused(encrypted));

    assert_eq!(extraction_errors(&probe, VIDEO), Ok(()));
    assert_eq!(extraction_errors(&probe, AUDIO), Ok(()));
    assert_eq!(
        extraction_errors(&probe, TEXT),
        Err(vec![SpecError::ExtractMp4Refused {
            track: TEXT,
            refusal: encrypted
        }])
    );
    // the track's row says why it has no extraction. A job that keeps the
    // track names it in its refusal alone
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mp4", Destination::Untouched);
    assert_eq!(refused_extractions(&spec, &probe), [(TEXT, encrypted)]);
    let remuxed = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    assert_eq!(refused_extractions(&remuxed, &probe), []);

    // ffmpeg reads an encoded track, which then extracts
    let mut ulaw = probe.clone();
    let unread = Mp4Refusal::Entry(EntryRefusal::UnknownEntry(FourCc(*b"ulaw")));
    ulaw.tracks[1].common_mut().unwrap().mp4 = Some(Mp4Facts::refused(unread));
    let both = [(AUDIO, unread), (TEXT, encrypted)];
    assert_eq!(refused_extractions(&spec, &ulaw), both);
    spec.transforms.push(TrackTransform {
        track: AUDIO,
        intents: Intents::Audio(AudioIntents {
            encode: Some(AudioEncode {
                codec: AudioCodec::Flac,
                bitrate_kbps: None,
                downmix: None,
            }),
            sync: None,
        }),
    });
    assert_eq!(refused_extractions(&spec, &ulaw), [(TEXT, encrypted)]);

    // a file the reader does not read has its reason shown once, for the
    // file, and none for each track
    let mut unread = info(vec![video(0), audio(1)]);
    unread.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    unread.container.mp4_reader_failure = Some("the file has no moov box".to_owned());
    assert_eq!(
        extraction_errors(&unread, AUDIO),
        Err(vec![SpecError::ExtractMp4Refused {
            track: AUDIO,
            refusal: Mp4Refusal::FileUnread
        }])
    );
    let spec = RemuxSpec::keeping_all(&unread, "in.mp4", "out.mkv");
    assert_eq!(refused_extractions(&spec, &unread), []);

    // a file of another container keeps its refusal
    let mut ts = info(vec![video(0)]);
    ts.container.format = Some("mpegts".to_owned());
    let subject = ExtractRef::Track(VIDEO);
    assert_eq!(
        extraction_errors(&ts, VIDEO),
        Err(vec![SpecError::ExtractNotMatroska { subject }])
    );
}

/// A kept WebVTT track is left out of the output, and the warning that
/// says so is the one that names it. Its extraction's refusal shows only
/// in a job that extracts it
#[test]
fn a_kept_track_the_output_leaves_out_is_named_by_that_warning_alone() {
    let web_vtt = Mp4Facts {
        uncarried: Some(Uncarried::WebVtt),
        ..Mp4Facts::refused(Mp4Refusal::Entry(EntryRefusal::WebVtt))
    };
    let probe = mp4_with_subtitles(web_vtt);
    let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    let found = warnings(&spec, &plan_context(&probe));
    let about_text: Vec<&Warning> = (found.iter())
        .filter(|warning| warning.track() == Some(TEXT))
        .collect();
    let left_out = Warning::Mp4TrackLeftOut {
        track: TEXT,
        kind: TrackKind::Subtitle,
        reason: LeftOut::Uncarried(Uncarried::WebVtt),
    };
    assert_eq!(about_text, [&left_out]);

    // dropped, nothing is said of it
    let mut dropped = spec.clone();
    dropped.select_tracks(&[VIDEO, AUDIO]).unwrap();
    assert_eq!(refused_extractions(&dropped, &probe), []);
    // a job that extracts it is told that it cannot be
    let mut extracting = dropped.clone();
    extracting.extracts = vec![Extraction::track(TEXT, "in.vtt")];
    let refusal = Mp4Refusal::Entry(EntryRefusal::WebVtt);
    assert_eq!(refused_extractions(&extracting, &probe), [(TEXT, refusal)]);
}

#[test]
fn an_mp4_cover_is_extracted_by_its_place() {
    let mut probe = mp4_with_subtitles(Mp4Facts::refused(Mp4Refusal::NoTrack));
    let mut cover = attachment(2);
    cover.filename = Some("cover.jpg".to_owned());
    probe.attachments = vec![attachment(1), cover];
    let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mp4", Destination::Untouched);
    spec.extracts = vec![Extraction::attachment(2, "cover.jpg")];

    assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
    let extraction = extraction_step(&spec, &probe);
    let places: Vec<u64> = extraction.attachments.iter().map(|a| a.place).collect();
    assert_eq!(places, [2]);
    assert!(matches!(extraction.container, SourceContainer::Mp4 { .. }));
}

/// A video that starts ahead of every track the output keeps of its MP4
/// starts at 0 in its IVF file, later than beside the output. The plan
/// says by how much. Subtitles lose their cues before 0 instead, and a
/// bare stream holds no times. ffmpeg writes the file of an encode that no
/// pass reads at its own times, from the start of the video's edit
#[test]
fn an_extracted_video_that_starts_ahead_of_the_output_is_warned_of_its_delay() {
    let mut probe = mp4_with_subtitles(mp4_extraction_facts(Mp4Answer::Served));
    let starts = [-383_333_333, -85_333_333, -800_000_000];
    for (track, start) in probe.tracks.iter_mut().zip(starts) {
        let facts = track.common_mut().unwrap().mp4.as_mut().unwrap();
        (facts.start_nanos, facts.first_block_nanos) = (Some(start), Some(start));
    }
    let as_codec = |probe: &mut MediaInfo, codec_id: &str| {
        probe.tracks[0].common_mut().unwrap().codec_id = Some(codec_id.to_owned());
    };
    as_codec(&mut probe, "V_AV1");
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.select_tracks(&[AUDIO]).unwrap();
    spec.extracts = vec![
        Extraction::track(VIDEO, "out.ivf"),
        Extraction::track(TEXT, "out.srt"),
    ];
    let delayed = |spec: &RemuxSpec, probe: &MediaInfo| -> Vec<Warning> {
        let found = warnings(spec, &plan_context(probe)).into_iter();
        found
            .filter(|w| matches!(w, Warning::Mp4ExtractionDelayed { .. }))
            .collect()
    };

    let video_delayed = Warning::Mp4ExtractionDelayed {
        track: VIDEO,
        kind: TrackKind::Video,
        millis: 298,
    };
    assert_eq!(delayed(&spec, &probe), [video_delayed]);

    // the output keeps the video
    let mut kept = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    kept.select_tracks(&[VIDEO, AUDIO]).unwrap();
    kept.extracts = spec.extracts.clone();
    assert_eq!(delayed(&kept, &probe), []);

    let mut encoded = spec.clone();
    encoded.transforms = vec![TrackTransform {
        track: VIDEO,
        intents: Intents::Video(VideoIntents {
            encode: Some(svt_av1_encode()),
            ..VideoIntents::default()
        }),
    }];
    assert_eq!(delayed(&encoded, &probe), []);

    as_codec(&mut probe, "V_MPEGH/ISO/HEVC");
    spec.extracts[0] = Extraction::track(VIDEO, "out.hevc");
    assert_eq!(delayed(&spec, &probe), []);
}

/// ffmpeg names an MPEG audio track of an MP4 MP3, whatever its layer.
/// The reader takes the layer from the frames. An MPEG-1 layer 2 track
/// extracts to an MP2 file, and verify expects the codec its CodecID names
#[tokio::test]
async fn an_mp2_track_of_an_mp4_is_extracted_and_verifies() {
    let dir = tempfile::tempdir().unwrap();
    let args = ["-f", "lavfi", "-i", "sine=duration=1", "-c:a", "mp2"];
    let input = ffmpeg_to_file(dir.path(), "in.mp4", &args);
    let tools = dev_tools();
    let probe = probe::probe_with(&tools, &input).await.unwrap();
    let (_, common) = probe.track(0).unwrap();
    assert_eq!(
        (common.codec.as_str(), common.codec_id.as_deref()),
        ("mp3", Some("A_MPEG/L2"))
    );

    let mut spec = RemuxSpec::keeping_all_to(&probe, &input, Destination::Untouched);
    spec.extracts = vec![Extraction::track(
        TrackRef::input(0),
        dir.path().join("in.mp2"),
    )];
    run_clean(&tools, &spec).await;
}

/// The facts of a TTML track, which the output leaves out
fn ttml_facts() -> Mp4Facts {
    Mp4Facts {
        uncarried: Some(Uncarried::Ttml),
        ..Mp4Facts::refused(Mp4Refusal::Entry(EntryRefusal::Ttml))
    }
}

/// A track the output leaves out has no change listed: not the language
/// the spec gives it, nor its sync. A track the output writes has its own
#[test]
fn a_track_the_output_leaves_out_has_no_change_listed() {
    let probe = mp4_with_subtitles(ttml_facts());
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    for track in &mut spec.tracks {
        track.language = Some("fr".to_owned());
    }
    spec.transforms = vec![TrackTransform {
        track: TEXT,
        intents: Intents::Subtitle(SubtitleIntents {
            sync: Some(TrackSync {
                shift_ms: 250,
                stretch: None,
            }),
        }),
    }];

    let listed = changes(&spec, &plan_context(&probe));
    let of = |track: TrackRef| listed.iter().filter(|c| c.track() == Some(track)).count();
    assert_eq!(of(TEXT), 0, "{listed:?}");
    assert_eq!(of(AUDIO), 1, "{listed:?}");
}

/// A job whose every kept track the output leaves out writes no file. It
/// is refused before it starts, and the refusal says what each track is.
/// So is such a job that extracts a track too
#[test]
fn a_job_whose_every_kept_track_is_left_out_is_refused() {
    let probe = mp4_with_subtitles(ttml_facts());
    let mut spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    spec.select_tracks(&[TEXT]).unwrap();

    let refused = SpecError::NothingLeftToWrite {
        left_out: vec![(TEXT, LeftOut::Uncarried(Uncarried::Ttml))],
    };
    assert_eq!(
        refused.to_string(),
        "nothing is left to write: track 2 is TTML, which remuxkit does not carry into Matroska"
    );
    assert_eq!(
        spec.validate(&plan_context(&probe)),
        Err(vec![refused.clone()])
    );
    let mut extracting = spec.clone();
    extracting.extracts = vec![Extraction::track(AUDIO, "in.ac3")];
    let errors = extracting.validate(&plan_context(&probe)).unwrap_err();
    assert!(errors.contains(&refused), "{errors:?}");

    // a track the output writes is enough
    let mut with_audio = RemuxSpec::keeping_all(&probe, "in.mp4", "out.mkv");
    with_audio.select_tracks(&[AUDIO, TEXT]).unwrap();
    assert_eq!(with_audio.validate(&plan_context(&probe)), Ok(()));
}
