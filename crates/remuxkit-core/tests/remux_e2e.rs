use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use remuxkit_core::chapter_file;
use remuxkit_core::error::Error;
use remuxkit_core::job::{self, JobEvent, JobOutcome, Verification};
use remuxkit_core::plan::{PlanContext, plan};
use remuxkit_core::probe::{self, MediaInfo, SourceChapters};
use remuxkit_core::spec::{
    AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, ChapterPlan, ChapterRow,
    Destination, Edit, EncoderSettings, Extraction, Intents, Preset, RemuxSpec, ScaleToFit,
    SpecError, SubtitleIntents, TrackRef, TrackSelection, TrackSync, TrackTransform, VideoCodec,
    VideoEncode, VideoEncoder, VideoIntents, X265Preset,
};
use remuxkit_core::testing;
use remuxkit_core::tools::{DecodeOn, ToolProgram, Tools};

/// The tools of a test. A tool that does not start fails the test
async fn verified_tools() -> Tools {
    let tools = Tools {
        ffprobe: testing::ffprobe(),
        ffmpeg: testing::ffmpeg(),
        decode_on: DecodeOn::Default,
        encode_gpus: BTreeMap::new(),
    };
    if let Err(e) = tools.verify().await {
        panic!("{e}");
    }

    tools
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("remuxkit-e2e-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    dir
}

/// Two seconds of test pattern with two audio tracks and a title
async fn synthesize(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let input = dir.join("input.mkv");
    let status = ffmpeg
        .command()
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x240:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=2"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args(["-c:v", "libx265", "-preset", "ultrafast", "-c:a", "ac3"])
        .args(["-x265-params", "log-level=error"])
        .args(["-metadata", "title=Synthetic Source"])
        .args(["-metadata:s:a:0", "language=eng"])
        .args(["-metadata:s:a:1", "language=ger"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the synthetic input");
    input
}

/// Two seconds of test pattern as AV1 with an Opus track, in a Matroska
/// file: tracks that a WebM file holds
async fn synthesize_for_webm(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let input = dir.join("input.mkv");
    // the encoder writes its settings to the terminal at any other level
    let status = ffmpeg
        .command()
        .env("SVT_LOG", "1")
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x240:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-map", "0:v", "-map", "1:a"])
        .args(["-c:v", "libsvtav1", "-preset", "11", "-c:a", "libopus"])
        .args(["-metadata", "title=Synthetic Source"])
        .args(["-metadata:s:a:0", "language=eng"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the input for WebM");
    input
}

/// Two seconds of test pattern with an AC-3 track and an SRT track, both
/// English; the SRT source file is removed so the directory stays countable
async fn synthesize_with_subtitle(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let subs = dir.join("source.srt");
    std::fs::write(&subs, "1\n00:00:00,500 --> 00:00:01,500\nHello\n").unwrap();
    let input = dir.join("input.mkv");
    let status = ffmpeg
        .command()
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x240:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .arg("-i")
        .arg(&subs)
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:s"])
        .args(["-c:v", "libx265", "-preset", "ultrafast"])
        .args(["-x265-params", "log-level=error"])
        .args(["-c:a", "ac3", "-c:s", "srt"])
        .args(["-metadata:s:a:0", "language=eng"])
        .args(["-metadata:s:s:0", "language=eng"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the subtitled input");
    std::fs::remove_file(&subs).unwrap();
    input
}

/// The indices the driver announced, in order
fn steps_announced(events: &[JobEvent]) -> Vec<usize> {
    events
        .iter()
        .filter_map(|e| match e {
            JobEvent::Step(i) => Some(*i),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn extractions_land_beside_an_untouched_source() {
    let tools = verified_tools().await;
    let dir = test_dir("extract");
    let input = synthesize_with_subtitle(&tools.ffmpeg, &dir).await;
    let before = std::fs::metadata(&input).unwrap().len();

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), Destination::Untouched);
    let audio = dir.join("input.eng.ac3");
    let subs = dir.join("input.eng.srt");
    spec.extracts = vec![
        Extraction::track(TrackRef::input(1), &audio),
        Extraction::track(TrackRef::input(2), &subs),
    ];

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    assert_eq!(steps_announced(&events), [0], "one read of the source");
    assert!(report.output.is_none(), "no container was written");
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }
    let verified: Vec<(&Path, bool)> = report
        .extracted
        .iter()
        .map(|e| (e.path.as_path(), e.size.is_some_and(|s| s > 0)))
        .collect();
    assert_eq!(verified, [(audio.as_path(), true), (subs.as_path(), true)]);
    for file in [&audio, &subs] {
        let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
        assert!(size > 0, "{} landed with content", file.display());
    }
    assert!(std::fs::read_to_string(&subs).unwrap().contains("Hello"));
    assert_eq!(
        std::fs::metadata(&input).unwrap().len(),
        before,
        "the source is untouched"
    );
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        3,
        "the input and its two extractions; no staging name left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ffmpeg_copies_the_codecs_the_extraction_does_not_write() {
    let tools = verified_tools().await;
    let dir = test_dir("extract-through-ffmpeg");
    let clip = |name: &str| {
        let goldens = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/extract/goldens");
        goldens.join(name).to_str().unwrap().to_owned()
    };
    // WavPack, then Opus
    let input = dir.join("input.mkv");
    let args = [
        "-v",
        "error",
        "-i",
        &clip("wavpack.mkv"),
        "-i",
        &clip("opus.mkv"),
    ];
    let map = [
        "-map",
        "0",
        "-map",
        "1",
        "-c",
        "copy",
        input.to_str().unwrap(),
    ];
    testing::run_tool(&tools.ffmpeg, &[&args[..], &map[..]].concat());

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), Destination::Untouched);
    let (wavpack, opus) = (dir.join("input.wv"), dir.join("input.opus"));
    spec.extracts = vec![
        Extraction::track(TrackRef::input(0), &wavpack),
        Extraction::track(TrackRef::input(1), &opus),
    ];
    let steps = plan(&spec, &testing::plan_context(&info)).steps;
    // remuxkit's own extraction, then ffmpeg's of the track it does not
    // write
    let titles: Vec<&str> = steps.iter().map(|step| step.title.as_str()).collect();
    assert_eq!(titles, ["extract", "extract"]);

    let report = job::run(&tools, &spec).wait().await.unwrap();
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }
    for file in [&wavpack, &opus] {
        testing::assert_decodes(&tools.ffmpeg, file);
    }
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        3,
        "the input and its two extractions; no staging name left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drop_and_keep_reads_once_and_remuxes_once() {
    let tools = verified_tools().await;
    let dir = test_dir("drop-and-keep");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let output = dir.join("out.mkv");

    // the German audio leaves the container and lands as a file
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    spec.tracks.retain(|t| t.id != 2);
    let german = dir.join("out.ger.ac3");
    spec.extracts
        .push(Extraction::track(TrackRef::input(2), &german));

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    assert_eq!(steps_announced(&events), [0, 1], "extract, then remux");
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }
    let tracks = tracks_of(report.output.as_ref().expect("the output was probed"));
    let kinds: Vec<&str> = tracks.iter().map(|t| t.0).collect();
    assert_eq!(kinds, ["video", "audio"]);
    assert!(std::fs::metadata(&german).unwrap().len() > 0);
    assert_eq!(report.extracted.len(), 1);
    assert_eq!(report.extracted[0].path, german);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        3,
        "the input, the output and the extraction"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// What a user borrows from: a bare audio stream and a subtitle file
async fn synthesize_extras(ffmpeg: &ToolProgram, dir: &Path) -> (PathBuf, PathBuf) {
    let audio = dir.join("commentary.ac3");
    let status = ffmpeg
        .command()
        .args(["-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "sine=frequency=660:duration=2"])
        .args(["-c:a", "ac3"])
        .arg(&audio)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg generates the extra audio");

    let subs = dir.join("subs.srt");
    std::fs::write(&subs, "1\n00:00:00,500 --> 00:00:01,500\nHello\n").unwrap();
    (audio, subs)
}

/// Every selectable track of file `source`, kept
fn borrow_all(spec: &mut RemuxSpec, source: usize, info: &probe::MediaInfo) {
    let tracks = info.tracks.iter();
    spec.tracks
        .extend(tracks.filter_map(|t| TrackSelection::keeping_from(source, t)));
}

/// The selectable tracks as (kind, language), output order
fn tracks_of(info: &probe::MediaInfo) -> Vec<(&'static str, Option<&str>)> {
    info.tracks
        .iter()
        .filter_map(|t| {
            let kind = match t {
                probe::Track::Video(_) => "video",
                probe::Track::Audio(_) => "audio",
                probe::Track::Subtitle(_) => "subtitle",
                _ => return None,
            };
            Some((kind, t.common()?.language.as_deref()))
        })
        .collect()
}

#[tokio::test]
async fn remux_round_trips_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("round-trip");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let output = dir.join("out.mkv");

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    // drop the German audio, promote the English one, retitle everything
    spec.tracks.retain(|t| t.id != 2);
    spec.tracks[1].default = Some(true);
    spec.tracks[1].language = Some("en".to_owned());
    spec.tracks[1].name = Edit::Set("Main Audio".to_owned());
    spec.title = Edit::Set("@Round Trip".to_owned());

    let mut running = job::run(&tools, &spec);
    let mut saw_progress = false;
    while let Some(event) = running.events.recv().await {
        if matches!(event, JobEvent::Progress(_)) {
            saw_progress = true;
        }
    }
    let report = running.wait().await.unwrap();

    assert!(saw_progress, "the --gui-mode protocol streamed progress");
    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));

    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }

    assert!(output.is_file(), "the output landed on its final path");
    assert!(
        !dir.join("out.mkv.remuxkit-tmp").exists(),
        "no temp file left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn in_place_edit_round_trips_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("in-place");
    let input = synthesize(&tools.ffmpeg, &dir).await;

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), Destination::InPlace);

    // retitle, promote the German audio, and re-tag the English one
    spec.title = Edit::Set("Edited In Place".to_owned());
    spec.make_default(TrackRef::input(2)).unwrap();
    spec.tracks[1].language = Some("de".to_owned());
    spec.tracks[1].name = Edit::Set("Was English".to_owned());

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }

    // the source itself carries the edits now; no other file appeared
    let edited = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(edited.container.title.as_deref(), Some("Edited In Place"));
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "an in-place job writes no new files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The start in milliseconds and the name of each chapter of a plain list
fn chapter_times_and_names(info: &MediaInfo) -> Vec<(u64, &str)> {
    let SourceChapters::Plain(list) = &info.chapters else {
        panic!("no plain list: {:?}", info.chapters);
    };
    let listed = list.iter();

    listed
        .map(|chapter| (chapter.nanos / 1_000_000, chapter.name.as_str()))
        .collect()
}

/// A job in place writes a list of chapters into a file that has none,
/// and its verification holds the file to the list. A second job renames
/// and moves one of those chapters by its UID, and the other goes
#[tokio::test]
async fn in_place_list_of_chapters_round_trips_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("in-place-chapters");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let row = |uid: Option<u64>, millis: u64, name: &str| ChapterRow {
        uid,
        start: std::time::Duration::from_millis(millis),
        name: name.to_owned(),
    };

    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.chapters, SourceChapters::None);
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), Destination::InPlace);
    spec.chapters = ChapterPlan::List(vec![row(None, 1000, "Middle"), row(None, 0, "Start")]);
    apply(&tools, &spec).await;

    let listed = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(
        chapter_times_and_names(&listed),
        [(0, "Start"), (1000, "Middle")]
    );

    let SourceChapters::Plain(list) = &listed.chapters else {
        unreachable!()
    };
    let mut spec = RemuxSpec::keeping_all_to(&listed, input.clone(), Destination::InPlace);
    spec.chapters = ChapterPlan::List(vec![row(list[1].uid, 1500, "End")]);
    apply(&tools, &spec).await;

    let edited = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(chapter_times_and_names(&edited), [(1500, "End")]);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        1,
        "an in-place job writes no new files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A job takes its output's chapters from a chapter file, into a new file
/// and then in place, and its verification holds each output to what the
/// file states
#[tokio::test]
async fn chapters_of_a_chapter_file_round_trip_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("chapter-file");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let list = dir.join("list.txt");
    let two = "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Start\n\
               CHAPTER02=00:00:01.500\nCHAPTER02NAME=Middle\n";
    std::fs::write(&list, two).unwrap();

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    spec.chapters = ChapterPlan::File(list.clone());
    apply(&tools, &spec).await;

    let muxed = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(
        chapter_times_and_names(&muxed),
        [(0, "Start"), (1500, "Middle")]
    );

    std::fs::write(&list, "CHAPTER01=00:00:00.500\nCHAPTER01NAME=Only\n").unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&muxed, output.clone(), Destination::InPlace);
    spec.chapters = ChapterPlan::File(list);
    apply(&tools, &spec).await;

    let edited = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(chapter_times_and_names(&edited), [(500, "Only")]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A job takes chapters that are no plain list from a chapter file of
/// XML, and its verification holds the output to the editions and the
/// chapters the file states. A job in place then puts a plain list of a
/// second XML file in their place
#[tokio::test]
async fn editions_of_an_xml_chapter_file_round_trip_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("chapter-xml");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let list = dir.join("list.xml");
    let atom = |start: &str, name: &str| {
        format!(
            "<ChapterAtom><ChapterTimeStart>{start}</ChapterTimeStart><ChapterDisplay>\
             <ChapterString>{name}</ChapterString><ChapterLanguage>eng</ChapterLanguage>\
             </ChapterDisplay></ChapterAtom>\n"
        )
    };
    let document = |editions: &[String]| {
        let editions = editions.iter();
        let editions = editions.map(|atoms| format!("<EditionEntry>\n{atoms}</EditionEntry>\n"));

        format!(
            "<?xml version=\"1.0\"?>\n<Chapters>\n{}</Chapters>\n",
            editions.collect::<String>()
        )
    };
    let first_cut = atom("00:00:00.000", "Start") + &atom("00:00:01.500", "Middle");
    let second_cut = atom("00:00:00.250", "Late start");
    std::fs::write(&list, document(&[first_cut, second_cut])).unwrap();

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    spec.chapters = ChapterPlan::File(list.clone());
    apply(&tools, &spec).await;

    let muxed = probe::probe_with(&tools, &output).await.unwrap();
    let two_editions = SourceChapters::Other {
        editions: 2,
        chapters: 3,
    };
    assert_eq!(muxed.chapters, two_editions);

    std::fs::write(&list, document(&[atom("00:00:00.500", "Only")])).unwrap();
    let mut spec = RemuxSpec::keeping_all_to(&muxed, output.clone(), Destination::InPlace);
    spec.chapters = ChapterPlan::File(list);
    apply(&tools, &spec).await;

    let edited = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(chapter_times_and_names(&edited), [(500, "Only")]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A chapter file that a job extracts holds the chapters of the job's
/// output, the UIDs the output's new chapters got among them. That holds
/// for a new file, for an edit in place and for a job that only extracts,
/// and each job's verification holds the chapter file to the plan
#[tokio::test]
async fn extracted_chapters_are_those_of_the_output_with_the_uids_it_gave_them() {
    let tools = verified_tools().await;
    let dir = test_dir("chapter-export");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let row = |uid: Option<u64>, millis: u64, name: &str| ChapterRow {
        uid,
        start: std::time::Duration::from_millis(millis),
        name: name.to_owned(),
    };

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let of_new_file = dir.join("out.chapters.xml");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    spec.chapters = ChapterPlan::List(vec![row(None, 0, "Start"), row(None, 1500, "Middle")]);
    spec.extracts.push(Extraction::chapters(&of_new_file));
    apply(&tools, &spec).await;

    let muxed = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(
        chapter_times_and_names(&muxed),
        [(0, "Start"), (1500, "Middle")]
    );
    let extracted = chapter_file::read(&of_new_file).unwrap();
    assert_eq!(extracted.listed(), muxed.chapters);

    let SourceChapters::Plain(list) = &muxed.chapters else {
        unreachable!()
    };
    let as_text = dir.join("edited.txt");
    let mut spec = RemuxSpec::keeping_all_to(&muxed, output.clone(), Destination::InPlace);
    spec.chapters = ChapterPlan::List(vec![
        row(list[0].uid, 0, "Opening"),
        row(list[1].uid, 1500, "Middle"),
        row(None, 2500, "End"),
    ]);
    spec.extracts.push(Extraction::chapters(&as_text));
    apply(&tools, &spec).await;

    assert_eq!(
        std::fs::read_to_string(&as_text).unwrap(),
        "CHAPTER01=00:00:00.000\nCHAPTER01NAME=Opening\nCHAPTER02=00:00:01.500\n\
         CHAPTER02NAME=Middle\nCHAPTER03=00:00:02.500\nCHAPTER03NAME=End\n"
    );

    let edited = probe::probe_with(&tools, &output).await.unwrap();
    let alone = dir.join("alone.xml");
    let mut spec = RemuxSpec::keeping_all_to(&edited, output.clone(), Destination::Untouched);
    spec.extracts.push(Extraction::chapters(&alone));
    apply(&tools, &spec).await;

    assert_eq!(
        chapter_file::read(&alone).unwrap().listed(),
        edited.chapters
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn in_place_attachment_swap_round_trips() {
    let tools = verified_tools().await;
    let dir = test_dir("in-place-attach");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let cover = synthesize_image(&tools.ffmpeg, &dir, "art.png", "64x96").await;
    let cover_bytes = std::fs::metadata(&cover).unwrap().len();

    // attach the cover under its reserved name
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert!(info.attachments.is_empty());
    let mut spec = RemuxSpec::keeping_all_to(&info, input.clone(), Destination::InPlace);
    spec.attachments.push(AttachmentSelection::Attach {
        path: cover.clone(),
        name: Some("cover.png".to_owned()),
    });
    apply(&tools, &spec).await;

    let with_cover = probe::probe_with(&tools, &input).await.unwrap();
    let stored: Vec<(Option<&str>, Option<u64>)> = with_cover
        .attachments
        .iter()
        .map(|a| (a.filename.as_deref(), a.size))
        .collect();
    assert_eq!(stored, [(Some("cover.png"), Some(cover_bytes))]);

    // then take it out again
    let mut spec = RemuxSpec::keeping_all_to(&with_cover, input.clone(), Destination::InPlace);
    spec.attachments.clear();
    apply(&tools, &spec).await;

    let bare = probe::probe_with(&tools, &input).await.unwrap();
    assert!(bare.attachments.is_empty(), "got: {:?}", bare.attachments);
    assert_eq!(
        std::fs::read_dir(&dir).unwrap().count(),
        2,
        "the input and the cover: an in-place job writes no new files"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A small real image in the format `name`'s extension asks for:
/// ffprobe reads an image attachment's header, so junk bytes would not do
async fn synthesize_image(ffmpeg: &ToolProgram, dir: &Path, name: &str, size: &str) -> PathBuf {
    let image = dir.join(name);
    let status = ffmpeg
        .command()
        .args(["-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", &format!("color=c=orange:size={size}")])
        .args(["-frames:v", "1"])
        .arg(&image)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the image");
    image
}

#[tokio::test]
async fn cover_names_follow_real_encoders_headers() {
    let tools = verified_tools().await;
    let dir = test_dir("cover-names");

    let portrait = synthesize_image(&tools.ffmpeg, &dir, "p.png", "64x96").await;
    let landscape = synthesize_image(&tools.ffmpeg, &dir, "l.jpg", "96x64").await;
    let square = synthesize_image(&tools.ffmpeg, &dir, "s.jpg", "64x64").await;
    assert_eq!(
        remuxkit_core::cover::cover_name(&portrait).unwrap(),
        "cover.png"
    );
    assert_eq!(
        remuxkit_core::cover::cover_name(&landscape).unwrap(),
        "cover_land.jpg"
    );
    assert_eq!(
        remuxkit_core::cover::cover_name(&square).unwrap(),
        "cover.jpg"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Run an in-place spec to a clean, successful finish
async fn apply(tools: &Tools, spec: &RemuxSpec) {
    let mut running = job::run(tools, spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }
}

#[tokio::test]
async fn staging_named_input_is_rejected_and_untouched() {
    let tools = verified_tools().await;
    let dir = test_dir("staging-alias");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let tmp_named = dir.join("out.mkv.remuxkit-tmp");
    std::fs::rename(&input, &tmp_named).unwrap();

    let info = probe::probe_with(&tools, &tmp_named).await.unwrap();
    let spec = RemuxSpec::keeping_all(&info, tmp_named.clone(), dir.join("out.mkv"));

    match job::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => {
            assert!(
                errors.contains(&SpecError::InputIsStaging),
                "got: {errors:?}"
            );
        }
        Err(other) => panic!("expected InvalidSpec, got: {other:?}"),
        Ok(_) => panic!("a self-overwriting remux must not run"),
    }
    assert!(tmp_named.is_file(), "the input must be untouched");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn webm_output_enforces_webm_compliance() {
    let tools = verified_tools().await;
    let dir = test_dir("webm");
    let input = synthesize(&tools.ffmpeg, &dir).await;

    // HEVC/AC-3 are not WebM codecs: the job is refused before it runs,
    // rather than a mislabeled Matroska file landing on a .webm path
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let spec = RemuxSpec::keeping_all(&info, input.clone(), dir.join("out.webm"));

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    match running.wait().await {
        Err(Error::InvalidSpec { errors }) => {
            let refused = |e: &SpecError| matches!(e, SpecError::NotInWebm { .. });
            assert!(
                !errors.is_empty() && errors.iter().all(refused),
                "got: {errors:?}"
            );
        }
        other => panic!("expected a compliance failure, got: {other:?}"),
    }
    assert!(
        !dir.join("out.webm").exists() && !dir.join("out.webm.remuxkit-tmp").exists(),
        "nothing may be left behind"
    );

    // remuxkit's MP4 reader names the codec of each track of an MP4, as a
    // Matroska entry does. The HEVC video and the AC-3 tracks are refused
    // before the job runs
    let mp4 = dir.join("input.mp4");
    let status = tools
        .ffmpeg
        .command()
        .args(["-v", "error", "-y", "-i"])
        .arg(&input)
        .args(["-map", "0", "-c", "copy"])
        .arg(&mp4)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg copies the input into an MP4");
    let info = probe::probe_with(&tools, &mp4).await.unwrap();
    let spec = RemuxSpec::keeping_all(&info, mp4.clone(), dir.join("out.webm"));
    let refused = |id, codec: &str| SpecError::NotInWebm {
        track: TrackRef::input(id),
        codec: codec.to_owned(),
    };
    match job::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => assert_eq!(
            errors,
            [refused(0, "hevc"), refused(1, "ac3"), refused(2, "ac3")]
        ),
        other => panic!("expected every track to be refused, got: {other:?}"),
    }
    assert!(!dir.join("out.webm").exists(), "nothing may be left behind");

    // the reader names the codec of each track of a fragmented MP4 too.
    // ffmpeg writes AC-3 into a fragmented MP4 only with `delay_moov`
    let fragmented = dir.join("input-fragmented.mp4");
    let status = tools
        .ffmpeg
        .command()
        .args(["-v", "error", "-y", "-i"])
        .arg(&input)
        .args([
            "-map",
            "0",
            "-c",
            "copy",
            "-movflags",
            "frag_keyframe+empty_moov+delay_moov",
        ])
        .arg(&fragmented)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(
        status.success(),
        "ffmpeg copies the input into a fragmented MP4"
    );
    let info = probe::probe_with(&tools, &fragmented).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, fragmented.clone(), dir.join("out.webm"));
    match job::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => assert_eq!(
            errors,
            [refused(0, "hevc"), refused(1, "ac3"), refused(2, "ac3")]
        ),
        other => panic!("expected every track to be refused, got: {other:?}"),
    }

    spec.select_tracks(&[TrackRef::input(1), TrackRef::input(2)])
        .unwrap();
    match job::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => {
            assert_eq!(errors, [refused(1, "ac3"), refused(2, "ac3")]);
        }
        other => panic!("expected both tracks to be refused, got: {other:?}"),
    }
    assert!(
        !dir.join("out.webm").exists() && !dir.join("out.webm.remuxkit-tmp").exists(),
        "nothing may be left behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Two seconds of test pattern in an MP4 file with a title: HEVC, and two
/// AAC tracks of which the second is no default track
async fn synthesize_mp4(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let input = dir.join("input.mp4");
    let status = ffmpeg
        .command()
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=320x240:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-f", "lavfi", "-i", "sine=frequency=880:duration=2"])
        .args(["-map", "0:v", "-map", "1:a", "-map", "2:a"])
        .args(["-c:v", "libx265", "-preset", "ultrafast", "-c:a", "aac"])
        .args(["-x265-params", "log-level=error"])
        .args(["-metadata", "title=An MP4 film"])
        .args(["-metadata:s:a:0", "language=eng"])
        .args(["-metadata:s:a:1", "language=ger"])
        .args(["-disposition:a:1", "0"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");

    assert!(status.success(), "ffmpeg generates the MP4 input");
    input
}

/// An MP4 input whose tracks remuxkit's MP4 reader serves is written by
/// remuxkit's muxer in one step, and verifies clean: plain, and with a
/// track dropped and another moved. The output has the file's title, its
/// cover as an attachment, and each track under the flags and the language
/// the file gives it
#[tokio::test]
async fn an_mp4_input_is_written_by_the_muxer_and_verifies() {
    use muxkit::{DocType, MatroskaFile};

    let tools = verified_tools().await;
    let dir = test_dir("mp4-written");
    let input = synthesize_mp4(&tools.ffmpeg, &dir).await;
    let mut tag = mp4ameta::Tag::read_from_path(&input).unwrap();
    tag.add_artwork(mp4ameta::Img::new(
        mp4ameta::ImgFmt::Png,
        b"not really a png".to_vec(),
    ));
    tag.write_to_path(&input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();

    for (name, moved) in [("plain.mkv", false), ("moved.mkv", true)] {
        let output = dir.join(name);
        let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
        if moved {
            // without the second audio track, and the first 250 ms later
            spec.select_tracks(&[TrackRef::input(0), TrackRef::input(1)])
                .unwrap();
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    sync: Some(TrackSync {
                        shift_ms: 250,
                        stretch: None,
                    }),
                    encode: None,
                }),
            });
        }

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();
        assert!(
            matches!(report.outcome, JobOutcome::Success),
            "{name}: {:?}",
            report.outcome
        );
        assert!(
            matches!(report.verification, Verification::Clean),
            "{name}: {:?}",
            report.verification
        );
        assert_eq!(steps_announced(&events), [0], "{name}: the muxer's step");

        let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
        assert_eq!(written.doc_type(), DocType::Matroska, "{name}");
        let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
        assert!(muxing_app.starts_with("muxkit "), "{name}: {muxing_app}");
        assert_eq!(written.info().title.as_deref(), Some("An MP4 film"));
        let covers: Vec<Option<&str>> = (written.attachments().iter())
            .map(|file| file.name.as_deref())
            .collect();
        assert_eq!(covers, [Some("cover.png")], "{name}");
        let tracks = if moved { 2 } else { 3 };
        let mut first = vec![None; tracks];
        let mut counted = vec![0u32; tracks];
        while let Some((number, packet)) = written.next_packet().unwrap() {
            let place = (number - 1) as usize;
            first[place].get_or_insert(packet.time);
            counted[place] += 1;
        }
        assert_eq!(counted[0], 50, "{name}: two seconds at 25 frames a second");
        assert!(counted[1..].iter().all(|count| *count > 80), "{name}");
        // the audio starts first: its encoder puts a frame ahead of the
        // sound, which the file's edit list plays before 0. The tracks are
        // moved together so that this frame lies at 0, and the picture
        // starts a frame of audio later. The shift then moves the audio
        let shift = std::time::Duration::from_millis(if moved { 250 } else { 0 });
        let a_frame = std::time::Duration::from_millis(25);
        assert_eq!(first[1], Some(shift), "{name}");
        let video = first[0].unwrap();
        assert!(!video.is_zero() && video < a_frame, "{name}: {video:?}");

        let probed = probe::probe_with(&tools, &output).await.unwrap();
        let said: Vec<(&str, Option<&str>, bool)> = (probed.selectable())
            .map(|(_, common)| {
                let language = common.language.as_deref();
                (common.codec.as_str(), language, common.default)
            })
            .collect();
        // the probe gives an undetermined language as none
        let expected = [
            ("hevc", None, true),
            ("aac", Some("eng"), true),
            ("aac", Some("ger"), false),
        ];
        assert_eq!(said, expected[..tracks], "{name}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Runs the job of `spec` with `tools`, and asserts that it succeeds,
/// verifies clean and is one step. `name` names the job in a message
async fn run_in_one_step(tools: &Tools, spec: &RemuxSpec, name: &str) {
    let mut running = job::run(tools, spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{name}: {:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{name}: {:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "{name}: one step");
}

/// An MP4 input of PQ whose video takes its RPUs from a file goes through
/// the probe, the plan, remuxkit's muxer and verify, in one step. Each
/// packet of the output lies where the plain remux of the file puts it,
/// with its flags. Each frame holds its frame of the plain remux and then
/// the file's RPU, after its last unit. The video is of Dolby Vision
/// profile 8, as the RPU is
#[tokio::test]
async fn an_mp4_input_converted_is_written_by_the_muxer_and_verifies() {
    use muxkit::MatroskaFile;
    use remuxkit_core::probe::{DvProfile, HdrFormat};
    use remuxkit_core::spec::{DolbyVision, RpuSource};

    let tools = verified_tools().await;
    let dir = test_dir("mp4-converted");
    let input = dir.join("in.mp4");
    testing::pq_source(&tools.ffmpeg, &[], &input);
    let info = probe::probe_with(&tools, &input).await.unwrap();
    // the source's 48 frames
    let rpu = testing::rpu_nal("pianist");
    let rpus = dir.join("in.bin");
    std::fs::write(&rpus, testing::rpu_file_of(&vec![rpu.clone(); 48])).unwrap();

    let plain = dir.join("plain.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), plain.clone());
    run_in_one_step(&tools, &spec, "plain").await;
    let converted = dir.join("converted.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), converted.clone());
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                source: RpuSource::File(rpus.clone()),
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    });
    run_in_one_step(&tools, &spec, "converted").await;

    let packets = |path: &Path| {
        let mut file = MatroskaFile::open(std::fs::File::open(path).unwrap()).unwrap();
        let mut packets = Vec::new();
        while let Some((track, packet)) = file.next_packet().unwrap() {
            let frame = packet.frames.iter().collect::<Vec<_>>().concat();
            packets.push((track, packet.time, packet.keyframe, frame));
        }
        packets
    };
    // the hvcC of x265 puts four bytes of length in front of each unit
    let with_rpu = |frame: &[u8]| {
        let length = (rpu.len() as u32).to_be_bytes();
        [frame, &length, &rpu].concat()
    };
    let expected: Vec<_> = (packets(&plain).into_iter())
        .map(|(track, time, keyframe, frame)| match track {
            1 => (track, time, keyframe, with_rpu(&frame)),
            _ => (track, time, keyframe, frame),
        })
        .collect();
    let written = packets(&converted);
    assert_eq!(written.len(), 48);
    assert!(written == expected, "the converted packets");

    let probed = probe::probe_with(&tools, &converted).await.unwrap();
    let video = probed.video(0).expect("a video track");
    assert!(
        matches!(video.hdr, HdrFormat::DolbyVision(DvProfile::P8 { .. })),
        "{:?}",
        video.hdr
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// A Matroska input of PQ whose video takes its RPUs from a file goes
/// through the probe, the plan, remuxkit's muxer and verify, in one step.
/// Each packet of the output lies where the plain remux of the file puts
/// it, with its flags. Each frame holds its frame of the plain remux and
/// then the file's RPU of its place in display order, after its last unit.
/// Each RPU of the file has an L1 average of its own. The video is of Dolby
/// Vision profile 8, as the RPUs are. Its Dolby Vision removed again in one
/// step of the muxer, each packet holds the plain remux's frame again
#[tokio::test]
async fn a_matroska_input_converted_is_written_by_the_muxer_and_verifies() {
    use dolby_vision::rpu::dovi_rpu::DoviRpu;
    use dolby_vision::rpu::extension_metadata::blocks::ExtMetadataBlock;
    use muxkit::MatroskaFile;
    use remuxkit_core::probe::{DvProfile, HdrFormat};
    use remuxkit_core::spec::{DolbyVision, DvTarget, RpuSource};

    let tools = verified_tools().await;
    let dir = test_dir("matroska-converted");
    let input = dir.join("in.mkv");
    testing::pq_source(&tools.ffmpeg, &[], &input);
    let info = probe::probe_with(&tools, &input).await.unwrap();
    // an RPU for each of the source's 48 frames, by its place in display
    // order
    let of_place = |place: u16| {
        let mut rpu = DoviRpu::parse_unspec62_nalu(&testing::rpu_nal("pianist")).unwrap();
        let dm = (rpu.vdr_dm_data.as_mut()).expect("the RPU has DM data");
        let Some(ExtMetadataBlock::Level1(level1)) = dm.get_block(1) else {
            panic!("the RPU has no L1 block");
        };
        let mut level1 = level1.clone();
        level1.avg_pq = 1000 + place;
        dm.replace_metadata_block(ExtMetadataBlock::Level1(level1))
            .unwrap();
        rpu.modified = true;
        rpu.write_hevc_unspec62_nalu().unwrap()
    };
    let by_place: Vec<Vec<u8>> = (0..48).map(of_place).collect();
    let rpus = dir.join("in.bin");
    std::fs::write(&rpus, testing::rpu_file_of(&by_place)).unwrap();

    let plain = dir.join("plain.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), plain.clone());
    run_in_one_step(&tools, &spec, "plain").await;
    let converted = dir.join("converted.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), converted.clone());
    let video_converted = |dolby_vision| TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(dolby_vision),
            ..VideoIntents::default()
        }),
    };
    spec.transforms.push(video_converted(DolbyVision {
        source: RpuSource::File(rpus.clone()),
        ..DolbyVision::default()
    }));
    run_in_one_step(&tools, &spec, "converted").await;

    let packets = |path: &Path| {
        let mut file = MatroskaFile::open(std::fs::File::open(path).unwrap()).unwrap();
        let muxing_app = file.info().muxing_app.clone().unwrap_or_default();
        assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
        let mut packets = Vec::new();
        while let Some((track, packet)) = file.next_packet().unwrap() {
            let frame = packet.frames.iter().collect::<Vec<_>>().concat();
            packets.push((track, packet.time, packet.keyframe, frame));
        }
        packets
    };
    let as_plain = packets(&plain);
    // a frame's place in display order is the place of its time among the
    // frames' times
    let mut shown: Vec<_> = as_plain.iter().map(|(_, time, _, _)| *time).collect();
    shown.sort_unstable();
    // the hvcC of x265 puts four bytes of length in front of each unit
    let with_rpu = |time, frame: &[u8]| {
        let rpu = &by_place[shown.binary_search(&time).unwrap()];
        let length = (rpu.len() as u32).to_be_bytes();
        [frame, &length, rpu].concat()
    };
    let expected: Vec<_> = (as_plain.iter())
        .map(|(track, time, keyframe, frame)| (*track, *time, *keyframe, with_rpu(*time, frame)))
        .collect();
    let written = packets(&converted);
    assert_eq!(written.len(), 48);
    assert!(written == expected, "the converted packets");
    let probed = probe::probe_with(&tools, &converted).await.unwrap();
    let video = probed.video(0).expect("a video track");
    assert!(
        matches!(video.hdr, HdrFormat::DolbyVision(DvProfile::P8 { .. })),
        "{:?}",
        video.hdr
    );

    let removed = dir.join("removed.mkv");
    let mut spec = RemuxSpec::keeping_all(&probed, converted.clone(), removed.clone());
    spec.transforms.push(video_converted(DolbyVision {
        target: DvTarget::Removed,
        ..DolbyVision::default()
    }));
    run_in_one_step(&tools, &spec, "removed").await;
    assert!(packets(&removed) == as_plain, "the packets without RPUs");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A profile 7 FEL clip with the RPUs of a film goes to 8.1 through the
/// probe, the plan, remuxkit's muxer and verify, in one step. The output
/// holds the NAL units dovi_tool writes of the clip at 8.1, in the packets
/// of the source: each at its time, with its keyframe flag
#[tokio::test]
async fn a_profile_7_clip_goes_to_81_with_the_units_dovi_tool_writes() {
    use muxkit::MatroskaFile;
    use remuxkit_core::probe::{DvProfile, Enhancement, HdrFormat};
    use remuxkit_core::spec::{DolbyVision, DvTarget};

    let tools = verified_tools().await;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("in.mkv");
    std::fs::copy(testing::dolby_vision_fixture("p7-fel.mkv"), &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let enhancement_of = |info: &MediaInfo| {
        let video = info.video(0).expect("a video track");
        let rpu = video.rpu.as_ref().expect("the track has RPUs");
        (video.hdr, rpu.enhancement)
    };
    assert_eq!(
        enhancement_of(&info),
        (
            HdrFormat::DolbyVision(DvProfile::P7),
            Some(Enhancement::Fel)
        )
    );

    let output = dir.path().join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Profile81,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    });
    run_in_one_step(&tools, &spec, "to 8.1").await;
    let written = probe::probe_with(&tools, &output).await.unwrap();
    assert_eq!(
        enhancement_of(&written),
        (HdrFormat::DolbyVision(DvProfile::P8 { compat_id: 1 }), None)
    );

    let packets = |path: &Path| {
        let mut file = MatroskaFile::open(std::fs::File::open(path).unwrap()).unwrap();
        let (mut places, mut units) = (Vec::new(), Vec::new());
        while let Some((_, packet)) = file.next_packet().unwrap() {
            places.push((packet.time, packet.keyframe));
            let frame = packet.frames.iter().collect::<Vec<_>>().concat();
            let mut rest = &frame[..];
            while let Some((length, after)) = rest.split_first_chunk::<4>() {
                let (unit, next) = after.split_at(u32::from_be_bytes(*length) as usize);
                units.push(unit.to_vec());
                rest = next;
            }
        }
        (places, units)
    };
    let (source_places, _) = packets(&input);
    let (places, units) = packets(&output);
    assert_eq!(places.len(), 96);
    assert_eq!(places, source_places);
    let stream = std::fs::read(testing::dolby_vision_fixture("p7-fel.p81.hevc")).unwrap();
    assert!(units == testing::nals(&stream), "the units at 8.1");
}

/// A Matroska input of PQ whose 21st frame's first NAL unit length runs
/// past the frame. Its video takes its RPUs from a file, in one step of
/// remuxkit's muxer. The damaged frame goes out as the source has it, and
/// the job warns of it and verifies clean. An extraction of the RPUs of
/// that output, which the muxer reads out as it writes the track, fails by
/// the frame's name: the frame holds no RPU that can be read. That job
/// leaves neither its output nor the RPU file
#[tokio::test]
async fn a_damaged_frame_of_a_converted_track_goes_out_as_the_source_has_it() {
    use muxkit::MatroskaFile;
    use remuxkit_core::job::JobError;
    use remuxkit_core::spec::{DolbyVision, RpuSource};

    let tools = verified_tools().await;
    let dir = test_dir("damaged-frame");
    let clean = dir.join("clean.mkv");
    testing::pq_source(&tools.ffmpeg, &[], &clean);
    let video_frames = |path: &Path| {
        let mut file = MatroskaFile::open(std::fs::File::open(path).unwrap()).unwrap();
        let mut frames = Vec::new();
        while let Some((track, packet)) = file.next_packet().unwrap() {
            if track == 1 {
                frames.push(packet.frames.iter().collect::<Vec<_>>().concat());
            }
        }
        frames
    };
    let frame = video_frames(&clean).swap_remove(20);
    let mut bytes = std::fs::read(&clean).unwrap();
    let at = bytes.windows(frame.len()).position(|w| w == frame).unwrap();
    let mut damaged = frame.clone();
    damaged[..4].copy_from_slice(&0x7FFF_FFF0_u32.to_be_bytes());
    bytes[at..at + frame.len()].copy_from_slice(&damaged);
    let input = dir.join("in.mkv");
    std::fs::write(&input, bytes).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let rpus = dir.join("in.bin");
    let rpu = testing::rpu_nal("pianist");
    std::fs::write(&rpus, testing::rpu_file_of(&vec![rpu; 48])).unwrap();

    let converted = dir.join("converted.mkv");
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), converted.clone());
    spec.transforms.push(TrackTransform {
        track: TrackRef::input(0),
        intents: Intents::Video(VideoIntents {
            dolby_vision: Some(DolbyVision {
                source: RpuSource::File(rpus.clone()),
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        }),
    });
    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::SuccessWithWarnings),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "one step");
    let warned = |event: &JobEvent| match event {
        JobEvent::Warning(warning) => warning.starts_with("track 0: 1 damaged frame"),
        _ => false,
    };
    assert_eq!(events.iter().filter(|e| warned(e)).count(), 1, "{events:?}");
    let written = video_frames(&converted);
    assert_eq!(written.len(), 48);
    assert!(written[20] == damaged, "the damaged frame is the source's");

    let probed = probe::probe_with(&tools, &converted).await.unwrap();
    let output = dir.join("extracted.mkv");
    let extracted = dir.join("out.bin");
    let mut spec = RemuxSpec::keeping_all(&probed, converted.clone(), output.clone());
    spec.extracts = vec![Extraction::rpu(TrackRef::input(0), &extracted)];
    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    match running.wait().await {
        Err(Error::Job(JobError::Mux { errors })) => {
            let named = |error: &String| error.contains("frame 20 in stream order");
            assert!(errors.iter().any(named), "{errors:?}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!output.exists() && !extracted.exists(), "no file is left");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A fragmented MP4 input is written by remuxkit's muxer in one step, and
/// verifies clean. The output has every frame of the file, and its tracks
/// start as far apart as the file's do: ffmpeg's fragmenter writes no edit
/// list, so the picture starts later than the sound by the frames its
/// encoder reorders
#[tokio::test]
async fn a_fragmented_mp4_is_written_by_the_muxer_and_verifies() {
    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("mp4-fragmented");
    let flat = synthesize_mp4(&tools.ffmpeg, &dir).await;
    let input = dir.join("fragmented.mp4");
    let status = (tools.ffmpeg.command())
        .args(["-v", "error", "-y", "-i"])
        .arg(&flat)
        .args(["-map", "0", "-c", "copy"])
        .args(["-movflags", "frag_keyframe+empty_moov+default_base_moof"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg fragments the MP4 input");
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    assert_eq!(written.info().title.as_deref(), Some("An MP4 film"));
    let mut counted = [0u32; 3];
    while let Some((number, _)) = written.next_packet().unwrap() {
        counted[(number - 1) as usize] += 1;
    }
    assert_eq!(counted[0], 50, "two seconds at 25 frames a second");
    assert!(counted[1..].iter().all(|count| *count > 80), "{counted:?}");

    // each track against the first audio track, in the file and in the
    // output, as ffprobe reads both
    let probed = probe::probe_with(&tools, &output).await.unwrap();
    let apart = |info: &probe::MediaInfo| -> Vec<f64> {
        let starts: Vec<f64> = (info.selectable())
            .map(|(_, common)| common.start_secs.unwrap())
            .collect();
        starts.iter().map(|start| start - starts[1]).collect()
    };
    let (of_file, of_output) = (apart(&info), apart(&probed));
    assert!(
        of_file[0] > 0.0,
        "the picture starts after the sound: {of_file:?}"
    );
    for (in_file, in_output) in of_file.iter().zip(&of_output) {
        assert!(
            (in_file - in_output).abs() < 0.001,
            "{of_file:?} {of_output:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// An MP4 of MPEG-4 part 2 with B frames under an `mp4v` entry, and AAC.
/// The probe, the plan, the mux and verify take it in one step of the
/// muxer: remuxkit's MP4 reader reads the picture, under the CodecID
/// ffmpeg writes of it, with every frame, and the sound. Each track lies as
/// far from the other as the reader's clocks have them, where the AAC's
/// first frame, which its edit list starts the media after, lies ahead of
/// the picture
#[tokio::test]
async fn an_mpeg4_part_2_picture_of_an_mp4_is_read_by_the_reader() {
    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("mp4-mpeg4-part-2");
    let input = dir.join("input.mp4");
    let status = (tools.ffmpeg.command())
        .args(["-v", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=duration=2:size=64x48:rate=25",
        ])
        .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=2"])
        .args(["-c:v", "mpeg4", "-bf", "2", "-g", "12", "-c:a", "aac"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg writes the MP4 input");
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let codec_ids: Vec<String> = (written.tracks().iter())
        .map(|entry| String::from_utf8_lossy(entry.child(muxkit::id::CODEC_ID).unwrap()).into())
        .collect();
    assert_eq!(codec_ids, ["V_MPEG4/ISO/ASP", "A_AAC"]);
    let mut pictures = 0;
    while let Some((number, _)) = written.next_packet().unwrap() {
        pictures += u32::from(number == 1);
    }
    assert_eq!(pictures, 50, "two seconds at 25 frames a second");

    let probed = probe::probe_with(&tools, &output).await.unwrap();
    let starts = |info: &probe::MediaInfo, start: &dyn Fn(&probe::TrackCommon) -> f64| {
        let starts: Vec<f64> = info.selectable().map(|(_, c)| start(c)).collect();
        starts[0] - starts[1]
    };
    let on_the_clocks = |common: &probe::TrackCommon| {
        let nanos = common.reader_facts().unwrap().start_nanos.unwrap();
        nanos as f64 / 1e9
    };
    let in_file = starts(&info, &on_the_clocks);
    let in_output = starts(&probed, &|common| common.start_secs.unwrap());
    assert!(in_file > 0.0, "the picture after the sound: {in_file}");
    assert!((in_file - in_output).abs() < 0.001, "{in_file} {in_output}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A `.webm` output of tracks WebM holds is written by remuxkit's muxer in
/// one step and verifies clean, as it is and with its audio moved. The
/// file says that it is a WebM file, counts in milliseconds, and has its
/// blocks in the order of their times, which the WebM guidelines ask of a
/// muxer
#[tokio::test]
async fn a_webm_output_is_written_in_time_order_and_verifies() {
    use muxkit::{DocType, MatroskaFile};

    let tools = verified_tools().await;
    let dir = test_dir("webm-written");
    let input = synthesize_for_webm(&tools.ffmpeg, &dir).await;
    let info = probe::probe_with(&tools, &input).await.unwrap();

    for (name, shift_ms) in [("plain.webm", None), ("moved.webm", Some(300))] {
        let output = dir.join(name);
        let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
        if let Some(shift_ms) = shift_ms {
            spec.transforms.push(TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    sync: Some(TrackSync {
                        shift_ms,
                        stretch: None,
                    }),
                    encode: None,
                }),
            });
        }

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();
        assert!(
            matches!(report.outcome, JobOutcome::Success),
            "{name}: {:?}",
            report.outcome
        );
        assert!(
            matches!(report.verification, Verification::Clean),
            "{name}: {:?}",
            report.verification
        );
        assert_eq!(steps_announced(&events), [0], "{name}: the muxer's step");

        let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
        assert_eq!(written.doc_type(), DocType::WebM, "{name}");
        assert_eq!(written.info().timestamp_scale, 1_000_000, "{name}");
        // the file is the muxer's
        let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
        assert!(muxing_app.starts_with("muxkit "), "{name}: {muxing_app}");
        let mut times = Vec::new();
        let mut of_audio = Vec::new();
        while let Some((number, packet)) = written.next_packet().unwrap() {
            times.push(packet.time);
            if number == 2 {
                of_audio.push(packet.time);
            }
        }
        assert!(times.len() > 100, "{name}: {} packets", times.len());
        assert!(times.is_sorted(), "{name}: a block goes back in time");
        // the audio starts where the shift puts its first packet, which
        // the source has within a frame of 0
        let moved = std::time::Duration::from_millis(shift_ms.unwrap_or(0) as u64);
        let a_frame = std::time::Duration::from_millis(25);
        assert!(
            of_audio[0] >= moved && of_audio[0] < moved + a_frame,
            "{name}: {:?}",
            of_audio[0]
        );

        let probed = probe::probe_with(&tools, &output).await.unwrap();
        let codecs: Vec<&str> = (probed.selectable())
            .map(|(_, common)| common.codec.as_str())
            .collect();
        assert_eq!(codecs, ["av1", "opus"], "{name}");
        assert_eq!(probed.container.title.as_deref(), Some("Synthetic Source"));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stale_spec_is_rejected_at_remux_time() {
    let tools = verified_tools().await;
    let dir = test_dir("stale");
    let input = synthesize(&tools.ffmpeg, &dir).await;

    let info = probe::probe_with(&tools, &input).await.unwrap();
    let mut spec = RemuxSpec::keeping_all(&info, input.clone(), dir.join("out.mkv"));
    let uid = spec.tracks[1].uid.expect("matroska tracks carry UIDs");
    spec.tracks[1].uid = Some(uid ^ 1); // "the file changed since probing"

    match job::run(&tools, &spec).wait().await {
        Err(Error::InvalidSpec { errors }) => {
            assert!(
                matches!(
                    errors[..],
                    [SpecError::UidMismatch {
                        track: TrackRef { id: 1, .. },
                        ..
                    }]
                ),
                "got: {errors:?}"
            );
        }
        Err(other) => panic!("expected InvalidSpec, got: {other:?}"),
        Ok(_) => panic!("a stale spec must not run a remux"),
    }
    assert!(
        !dir.join("out.mkv").exists() && !dir.join("out.mkv.remuxkit-tmp").exists(),
        "nothing may be written for a rejected spec"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn borrowed_tracks_round_trip_through_verification() {
    let tools = verified_tools().await;
    let dir = test_dir("extras");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let (audio, subs) = synthesize_extras(&tools.ffmpeg, &dir).await;
    let output = dir.join("out.mkv");

    let probes = [
        probe::probe_with(&tools, &input).await.unwrap(),
        probe::probe_with(&tools, &audio).await.unwrap(),
        probe::probe_with(&tools, &subs).await.unwrap(),
    ];
    let mut spec = RemuxSpec::keeping_all(&probes[0], input.clone(), output.clone());
    spec.extras = vec![audio, subs];
    borrow_all(&mut spec, 1, &probes[1]);
    borrow_all(&mut spec, 2, &probes[2]);

    // the borrowed audio between the input's two, as the new default; the
    // subtitle tagged and named
    let commentary = TrackRef::new(1, 0);
    let subtitle = TrackRef::new(2, 0);
    spec.select_tracks(&[
        TrackRef::input(0),
        TrackRef::input(1),
        commentary,
        TrackRef::input(2),
        subtitle,
    ])
    .unwrap();
    spec.make_default(commentary).unwrap();
    let t = spec.track_mut(subtitle).unwrap();
    t.language = Some("en".to_owned());
    t.name = Edit::Set("English".to_owned());

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }

    let tracks = tracks_of(report.output.as_ref().expect("the output was probed"));
    let kinds: Vec<&str> = tracks.iter().map(|t| t.0).collect();
    assert_eq!(kinds, ["video", "audio", "audio", "audio", "subtitle"]);
    assert_eq!(tracks[1].1, Some("eng"));
    assert_eq!(tracks[3].1, Some("ger"));
    assert_eq!(tracks[4].1, Some("eng"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_container_builds_from_bare_streams() {
    let tools = verified_tools().await;
    let dir = test_dir("from-scratch");
    let source = synthesize(&tools.ffmpeg, &dir).await;
    let (audio, subs) = synthesize_extras(&tools.ffmpeg, &dir).await;

    // the video as a bare stream is the container-to-be
    let video = dir.join("video.hevc");
    let status = tools
        .ffmpeg
        .command()
        .args(["-v", "error", "-y", "-i"])
        .arg(&source)
        .args(["-map", "0:v", "-c", "copy"])
        .arg(&video)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg extracts the bare video");

    let probes = [
        probe::probe_with(&tools, &video).await.unwrap(),
        probe::probe_with(&tools, &audio).await.unwrap(),
        probe::probe_with(&tools, &subs).await.unwrap(),
    ];
    let mut spec = RemuxSpec::keeping_all(&probes[0], video.clone(), dir.join("built.mkv"));
    spec.extras = vec![audio, subs];
    borrow_all(&mut spec, 1, &probes[1]);
    borrow_all(&mut spec, 2, &probes[2]);
    spec.title = Edit::Set("Built".to_owned());

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();

    assert!(matches!(
        report.outcome,
        JobOutcome::Success | JobOutcome::SuccessWithWarnings
    ));
    match &report.verification {
        Verification::Clean => {}
        other => panic!("expected clean verification, got: {other:?}"),
    }
    let tracks = tracks_of(report.output.as_ref().expect("the output was probed"));
    let kinds: Vec<&str> = tracks.iter().map(|t| t.0).collect();
    assert_eq!(kinds, ["video", "audio", "subtitle"]);

    let _ = std::fs::remove_dir_all(&dir);
}

/// The start in seconds of every packet of the streams `select` names,
/// `a` or `s`, with the stream it belongs to
async fn packet_starts(tools: &Tools, path: &Path, select: &str) -> Vec<(u32, f64)> {
    let output = tools
        .ffprobe
        .command()
        .args(["-v", "error", "-select_streams", select])
        .args(["-show_entries", "packet=stream_index,pts_time"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .expect("ffprobe launches");
    assert!(output.status.success(), "ffprobe reads the output");

    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let (stream, secs) = line.split_once(',')?;
            Some((stream.parse().ok()?, secs.parse().ok()?))
        })
        .collect()
}

#[tokio::test]
async fn a_sync_moves_the_audio_and_the_cues_of_a_kept_and_a_borrowed_subtitle() {
    let tools = verified_tools().await;
    let dir = test_dir("sync");
    // the input's subtitle has one cue, at 0.5 s
    let input = synthesize_with_subtitle(&tools.ffmpeg, &dir).await;
    // a borrowed SRT, which no conversion could read, with two
    let subs = dir.join("extra.srt");
    std::fs::write(
        &subs,
        "1\n00:00:00,500 --> 00:00:00,900\nOne\n\n2\n00:00:01,000 --> 00:00:01,400\nTwo\n",
    )
    .unwrap();
    let output = dir.join("out.mkv");

    let probes = [
        probe::probe_with(&tools, &input).await.unwrap(),
        probe::probe_with(&tools, &subs).await.unwrap(),
    ];
    let mut spec = RemuxSpec::keeping_all(&probes[0], input.clone(), output.clone());
    spec.extras = vec![subs];
    borrow_all(&mut spec, 1, &probes[1]);

    let synced = |track, shift_ms, stretch: Option<&str>| TrackTransform {
        track,
        intents: Intents::Subtitle(SubtitleIntents {
            sync: Some(TrackSync {
                shift_ms,
                stretch: stretch.map(|r| r.parse().unwrap()),
            }),
        }),
    };
    // the audio is shifted alone: a stretch would not change its speed
    let audio = TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::of(probe::TrackKind::Audio).with_sync(Some(TrackSync {
            shift_ms: 500,
            stretch: None,
        })),
    };
    spec.transforms = vec![
        audio,
        synced(TrackRef::input(2), 250, None),
        synced(TrackRef::new(1, 0), -100, Some("25/24")),
    ];

    let audio_starts = packet_starts(&tools, &input, "a").await;
    apply(&tools, &spec).await;

    // the audio's first packet, from wherever the encoder put it, half a
    // second later
    let first = |starts: &[(u32, f64)]| starts.first().map(|(_, secs)| *secs).unwrap();
    let moved = first(&packet_starts(&tools, &output, "a").await) - first(&audio_starts);
    assert!((moved - 0.5).abs() < 0.002, "the audio moved {moved} s");

    // output order: video, audio, the input's subtitle, the borrowed one
    let cues = packet_starts(&tools, &output, "s").await;
    let of = |stream: u32| -> Vec<f64> {
        let times = cues.iter().filter(|(s, _)| *s == stream);
        times.map(|(_, secs)| *secs).collect()
    };
    // the mux stretches first, then shifts, and keeps whole milliseconds
    let stretched = |secs: f64| secs * 25.0 / 24.0 - 0.1;
    for (stream, expected) in [(2, vec![0.75]), (3, vec![stretched(0.5), stretched(1.0)])] {
        let actual = of(stream);
        assert_eq!(actual.len(), expected.len(), "stream {stream}: {actual:?}");
        for (a, e) in actual.iter().zip(&expected) {
            assert!(
                (a - e).abs() < 0.002,
                "stream {stream}: {actual:?}, expected {expected:?}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// The encode of `track` to Opus at 64 kbps
fn to_opus(track: TrackRef) -> TrackTransform {
    TrackTransform {
        track,
        intents: Intents::Audio(AudioIntents {
            encode: Some(AudioEncode {
                codec: AudioCodec::Opus,
                bitrate_kbps: Some(64),
                downmix: None,
            }),
            sync: None,
        }),
    }
}

/// The English track moved by 40 ms, which the mux makes
fn english_shifted() -> TrackTransform {
    let shift = TrackSync {
        shift_ms: 40,
        stretch: None,
    };

    TrackTransform {
        track: TrackRef::input(1),
        intents: Intents::of(probe::TrackKind::Audio).with_sync(Some(shift)),
    }
}

/// The codec and the language of each audio track of `info`
fn audio_tracks(info: &probe::MediaInfo) -> Vec<(&str, Option<&str>)> {
    info.selectable()
        .filter(|(kind, _)| *kind == probe::TrackKind::Audio)
        .map(|(_, common)| (common.codec.as_str(), common.language.as_deref()))
        .collect()
}

#[tokio::test]
async fn an_encoded_track_is_kept_and_extracted_beside_a_track_synced_or_not() {
    let tools = verified_tools().await;

    // the mux feeds ffmpeg and writes the container in one step, and makes
    // the sync of the other track there too
    let routes = [("plain", false, vec![0]), ("synced", true, vec![0])];
    for (route, synced, steps) in routes {
        let dir = test_dir(&format!("encode-{route}"));
        // an English and a German AC-3
        let input = synthesize(&tools.ffmpeg, &dir).await;
        let output = dir.join("out.mkv");

        let info = probe::probe_with(&tools, &input).await.unwrap();
        let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
        let german = TrackRef::input(2);
        let extracted = dir.join("out.ger.opus");
        spec.extracts.push(Extraction::track(german, &extracted));
        spec.transforms = vec![to_opus(german)];
        if synced {
            spec.transforms.push(english_shifted());
        }

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success, "{route}");
        assert_eq!(steps_announced(&events), steps, "{route}");
        assert!(events.contains(&JobEvent::Progress(1.0)), "{route}");
        match &report.verification {
            Verification::Clean => {}
            other => panic!("{route}: expected clean verification, got: {other:?}"),
        }

        // the German track comes back as Opus, with the language ffmpeg
        // left out
        let written = report.output.as_ref().expect("the output was probed");
        let expected = [("ac3", Some("eng")), ("opus", Some("ger"))];
        assert_eq!(audio_tracks(written), expected, "{route}");

        let file = probe::probe_with(&tools, &extracted).await.unwrap();
        let codecs: Vec<&str> = file.selectable().map(|(_, c)| c.codec.as_str()).collect();
        assert_eq!(codecs, ["opus"], "{route}");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            3,
            "{route}: the input, the output and the extraction; no scratch left behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The encode of `track` to HEVC, scaled down to fit in 160 by 120 pixels
fn to_small_hevc(track: TrackRef) -> TrackTransform {
    let encode = VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        settings: EncoderSettings::simple(30, Some(Preset::X265(X265Preset::UltraFast))),
        crop: None,
        scale: Some(ScaleToFit {
            width: 160,
            height: 120,
        }),
        fel: None,
    };

    TrackTransform {
        track,
        intents: Intents::Video(VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        }),
    }
}

#[tokio::test]
async fn an_encoded_video_track_is_kept_beside_a_track_synced_or_not() {
    let tools = verified_tools().await;

    // the mux feeds ffmpeg and writes the container in one step, and makes
    // the sync of the other track there too
    let routes = [("plain", false, vec![0]), ("synced", true, vec![0])];
    for (route, synced, steps) in routes {
        let dir = test_dir(&format!("video-encode-{route}"));
        // 320 by 240 pixels of HEVC at 25 frames a second
        let input = synthesize(&tools.ffmpeg, &dir).await;
        let output = dir.join("out.mkv");

        let info = probe::probe_with(&tools, &input).await.unwrap();
        let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
        spec.transforms = vec![to_small_hevc(TrackRef::input(0))];
        if synced {
            spec.transforms.push(english_shifted());
        }

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success, "{route}");
        assert_eq!(steps_announced(&events), steps, "{route}");
        assert!(events.contains(&JobEvent::Progress(1.0)), "{route}");
        // the decoder is whatever this machine decodes on
        let decoders = (events.iter()).filter(|event| matches!(event, JobEvent::Decoder(_)));
        assert_eq!(decoders.count(), 1, "{route}");
        assert!(
            events.contains(&JobEvent::Encoder("CPU (x265)".to_owned())),
            "{route}"
        );
        match &report.verification {
            Verification::Clean => {}
            other => panic!("{route}: expected clean verification, got: {other:?}"),
        }

        let written = report.output.as_ref().expect("the output was probed");
        let video = written.video(0).expect("the output keeps the video");
        let picture = (video.common.codec.as_str(), video.width, video.height);
        assert_eq!(picture, ("hevc", 160, 120), "{route}");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            2,
            "{route}: the input and the output; no scratch left behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_derived_track_is_kept_beside_its_source_track_synced_or_not() {
    let tools = verified_tools().await;

    // the mux names the track as it writes it, with the other track
    // synced or not
    let routes: [(&str, bool, &[&str]); 2] =
        [("plain", false, &["encode"]), ("synced", true, &["encode"])];
    for (route, synced, expected_steps) in routes {
        let dir = test_dir(&format!("derived-{route}"));
        // an English and a German AC-3
        let input = synthesize(&tools.ffmpeg, &dir).await;
        let output = dir.join("out.mkv");

        let info = probe::probe_with(&tools, &input).await.unwrap();
        let mut spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
        let derived = TrackRef::input(2).nth_derived(1);
        spec.keep_derived(derived, std::slice::from_ref(&info))
            .unwrap();
        spec.track_mut(derived).unwrap().name = Edit::Set("Opus".to_owned());
        spec.transforms = vec![to_opus(derived)];
        if synced {
            spec.transforms.push(english_shifted());
        }

        let context = PlanContext::read(&tools, &spec).await.unwrap();
        let planned = plan(&spec, &context).steps;
        let titles: Vec<&str> = planned.iter().map(|step| step.title.as_str()).collect();
        assert_eq!(titles, expected_steps, "{route}");

        let mut running = job::run(&tools, &spec);
        while running.events.recv().await.is_some() {}
        let report = running.wait().await.unwrap();

        assert_eq!(report.outcome, JobOutcome::Success, "{route}");
        match &report.verification {
            Verification::Clean => {}
            other => panic!("{route}: expected clean verification, got: {other:?}"),
        }

        // the Opus follows the German AC-3 it is made from, with that
        // track's language and a name of its own
        let written = report.output.as_ref().expect("the output was probed");
        let expected = [
            ("ac3", Some("eng")),
            ("ac3", Some("ger")),
            ("opus", Some("ger")),
        ];
        assert_eq!(audio_tracks(written), expected, "{route}");
        let opus = written.audio(3).expect("the fourth track");
        assert_eq!(opus.common.title.as_deref(), Some("Opus"), "{route}");
        assert!(!opus.common.default, "{route}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A transport stream goes through ffmpeg's pipe into remuxkit's muxer.
/// The output starts with the earlier of its two tracks, and the other
/// starts as much later as the file has it
#[tokio::test]
async fn a_transport_stream_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::testing::{
        TS_AC3, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit, ffmpeg_to_file, mpeg_ts,
    };

    let tools = verified_tools().await;
    let dir = test_dir("transport-stream");
    // a second of AC-3 at 192 kb/s and 48 kHz: frames of 768 bytes that
    // last 32 ms, 2880 ticks of the stream's clock (ATSC A/52, table 5.18)
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let ac3 = ffmpeg_to_file(
        &dir,
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-b:a", "192k", "-f", "ac3",
        ],
    );
    let bytes = std::fs::read(ac3).unwrap();
    let frames: Vec<&[u8]> = bytes.chunks(768).collect();
    let stream = |pid: u16, start: u64| TsStream {
        pid,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: (frames.iter().enumerate())
            .map(|(n, frame)| TsUnit::at(start + n as u64 * 2880, frame.to_vec()))
            .collect(),
    };
    // 10 s into the stream's clock, and a tenth of a second later
    let start = 10 * TS_TICKS_PER_SECOND;
    let input = dir.join("in.ts");
    let file = mpeg_ts(&[stream(0x100, start + 9_000), stream(0x101, start)]);
    std::fs::write(&input, file).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("mpegts"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let mut first: [Option<Duration>; 2] = [None; 2];
    let mut counted = [0usize; 2];
    while let Some((number, packet)) = written.next_packet().unwrap() {
        let track = (number - 1) as usize;
        first[track].get_or_insert(packet.time);
        counted[track] += 1;
    }
    assert_eq!(counted, [frames.len(); 2]);
    // to the millisecond: the output counts in the ticks of its sound
    let millis = |time: Option<Duration>| (time.unwrap().as_micros() + 500) / 1000;
    assert_eq!([millis(first[0]), millis(first[1])], [100, 0]);
}

/// A file of sound alone goes through the probe, the plan, ffmpeg's pipe
/// and the muxer. The probe reads the first frame of the DTS fixture: 16
/// blocks of 32 samples at 48 kHz (ETSI TS 102 114). Each frame lies at its
/// count of frames from 0, and the entry states the DefaultDuration that
/// mkvmerge states: one frame, 10,666,667 ns to the nearest nanosecond
#[tokio::test]
async fn a_file_of_sound_alone_is_written_by_the_muxer_frame_by_frame() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("sound-alone");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound/tone.dts");
    let input = dir.join("in.dts");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("dts"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let lasts = written.tracks()[0].default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(10_666_667)));
    let scale = u128::from(written.info().timestamp_scale);
    let mut frames = 0;
    while let Some((_, packet)) = written.next_packet().unwrap() {
        let counted = frames * 512 * 1_000_000_000 / 48_000;
        let off = packet.time.as_nanos().abs_diff(counted);
        assert!(
            off <= scale / 2,
            "frame {frames} lies {off} ns from its count"
        );
        frames += 1;
    }
    assert_eq!(frames, 47);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare DTS file at 44.1 kHz goes through the probe, the plan, ffmpeg's
/// pipe and the muxer, and verifies. Each of its frames of 512 samples
/// (ETSI TS 102 114) lies at its count of frames from 0. ffmpeg's stream
/// has frame 129 1.29 ms early: it times the file in ticks of 90 kHz, and
/// cuts each frame's 1044.90 ticks down to 1044 (`libavformat/rawdec.c`).
/// The entry states the DefaultDuration that mkvmerge states: one frame,
/// 11,609,977 ns to the nearest nanosecond
#[tokio::test]
async fn a_bare_dts_file_at_44_1_khz_is_written_by_the_muxer_at_its_frames_count() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("sound-alone-44-1");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-sound/tone-44100.dts");
    let input = dir.join("in.dts");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    while running.events.recv().await.is_some() {}
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let lasts = written.tracks()[0].default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(11_609_977)));
    let scale = u128::from(written.info().timestamp_scale);
    let mut frames = 0;
    while let Some((_, packet)) = written.next_packet().unwrap() {
        let counted = frames * 512 * 1_000_000_000 / 44_100;
        let off = packet.time.as_nanos().abs_diff(counted);
        assert!(
            off <= scale / 2,
            "frame {frames} lies {off} ns from its count"
        );
        frames += 1;
    }
    assert_eq!(frames, 130);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A SubRip file whose text is in Windows-1252 goes through ffmpeg's pipe
/// into remuxkit's muxer. The probe says the text is not UTF-8, the plan
/// warns that it is read as Windows-1252, and the output holds the cues in
/// UTF-8 with mkvmerge's line ends
#[tokio::test]
async fn a_subrip_file_in_windows_1252_is_written_by_the_muxer_in_utf8_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::probe::TextEncoding;
    use remuxkit_core::warnings::Warning;

    let tools = verified_tools().await;
    let dir = test_dir("subrip-windows-1252");
    let input = dir.join("in.srt");
    // "Grüße" and "– €" in Windows-1252, where 0x96 is the en dash and 0x80
    // the euro sign
    let cues = b"1\r\n00:00:01,000 --> 00:00:02,500\r\nGr\xFC\xDFe\r\n\x96 \x80\r\n\r\n\
                 2\r\n00:00:04,000 --> 00:00:05,000\r\nEnd\r\n";
    std::fs::write(&input, cues).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("srt"));
    assert_eq!(
        info.container.text_encoding,
        Some(TextEncoding::Windows1252)
    );
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());
    let warned = plan(&spec, &testing::plan_context(&info)).warnings;
    let read = Warning::TextReadAsWindows1252 {
        track: TrackRef::input(0),
    };
    assert!(warned.contains(&read), "{warned:?}");

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let mut blocks = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        let text = packet.frames.iter().collect::<Vec<_>>().concat();
        blocks.push((
            packet.time,
            packet.duration,
            String::from_utf8(text).unwrap(),
        ));
    }
    let block = |at_ms, lasts_ms, text: &str| {
        let lasts = Some(Duration::from_millis(lasts_ms));
        (Duration::from_millis(at_ms), lasts, text.to_owned())
    };
    assert_eq!(
        blocks,
        [block(1000, 1500, "Grüße\r\n– €"), block(4000, 1000, "End")]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An AVI file with B pictures goes through ffmpeg's pipe into remuxkit's
/// muxer. Its picture of MPEG-4 part 2 is a track of Video for Windows,
/// each frame at the place its chunk has among the picture's, as mkvmerge
/// writes it: two seconds at 25 frames a second
#[tokio::test]
async fn an_avi_file_with_b_pictures_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::testing::ffmpeg_to_file;

    let tools = verified_tools().await;
    let dir = test_dir("avi");
    let picture = "testsrc2=size=64x48:rate=25:duration=2";
    let tone = "sine=frequency=440:sample_rate=48000:duration=2";
    let input = ffmpeg_to_file(
        &dir,
        "in.avi",
        &[
            "-f", "lavfi", "-i", picture, "-f", "lavfi", "-i", tone, "-c:v", "mpeg4", "-bf", "2",
            "-c:a", "ac3", "-f", "avi",
        ],
    );
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("avi"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let codec_id = written.tracks()[0]
        .child(muxkit::id::CODEC_ID)
        .map(<[u8]>::to_vec);
    assert_eq!(codec_id.as_deref(), Some(&b"V_MS/VFW/FOURCC"[..]));
    let mut times: [Vec<Duration>; 2] = [Vec::new(), Vec::new()];
    while let Some((number, packet)) = written.next_packet().unwrap() {
        times[(number - 1) as usize].push(packet.time);
    }
    let frames: Vec<Duration> = (0..50).map(|n| Duration::from_millis(40 * n)).collect();
    assert_eq!(times[0], frames);
    assert_eq!(times[1].first(), Some(&Duration::ZERO));
}

/// A transport stream with AAC in ADTS goes through a scratch Matroska file
/// that ffmpeg writes, into remuxkit's muxer. The AAC track has the entry
/// mkvmerge writes of it, and the scratch file is gone after the job
#[tokio::test]
async fn a_transport_stream_with_aac_is_written_through_a_scratch_file_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::testing::{
        TS_AC3, TS_ADTS_AAC, TS_AUDIO_STREAM, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream,
        TsUnit, ffmpeg_to_file, mpeg_ts,
    };

    let tools = verified_tools().await;
    let dir = test_dir("transport-stream-aac");
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let encoded = |name: &str, codec: &[&str]| {
        let args = [&["-f", "lavfi", "-i", tone, "-ac", "2"][..], codec].concat();
        std::fs::read(ffmpeg_to_file(&dir, name, &args)).unwrap()
    };
    // AC-3 at 192 kb/s and 48 kHz: frames of 768 bytes that last 2880
    // ticks of the stream's clock (ATSC A/52, table 5.18)
    let ac3 = encoded("tone.ac3", &["-c:a", "ac3", "-b:a", "192k", "-f", "ac3"]);
    let ac3: Vec<&[u8]> = ac3.chunks(768).collect();
    // AAC in ADTS, each frame as long as its header's aac_frame_length
    // says, and 1024 samples: 1920 ticks (ISO/IEC 13818-7, 6.2)
    let adts = encoded("tone.aac", &["-c:a", "aac", "-f", "adts"]);
    let mut aac: Vec<&[u8]> = Vec::new();
    let mut at = 0;
    while at < adts.len() {
        let length = usize::from(adts[at + 3] & 0x03) << 11
            | usize::from(adts[at + 4]) << 3
            | usize::from(adts[at + 5]) >> 5;
        aac.push(&adts[at..at + length]);
        at += length;
    }
    let start = 10 * TS_TICKS_PER_SECOND;
    let stream = |pid, stream_type, stream_id, frames: &[&[u8]], ticks: u64| TsStream {
        pid,
        stream_type,
        stream_id,
        language: None,
        units: (frames.iter().enumerate())
            .map(|(n, frame)| TsUnit::at(start + n as u64 * ticks, frame.to_vec()))
            .collect(),
    };
    let input = dir.join("in.ts");
    let file = mpeg_ts(&[
        stream(0x100, TS_AC3, TS_PRIVATE_STREAM_1, &ac3, 2880),
        stream(0x101, TS_ADTS_AAC, TS_AUDIO_STREAM, &aac, 1920),
    ]);
    std::fs::write(&input, file).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let aac_entry = written.tracks()[1].clone();
    // AAC LC, 48 kHz, two channels (ISO/IEC 14496-3, 1.6.2.1)
    assert_eq!(aac_entry.codec_private(), Some(&[0x11, 0x90][..]));
    assert_eq!(
        aac_entry.default_duration(),
        Some(Duration::from_nanos(21_333_333))
    );
    let mut counted = [0usize; 2];
    while let Some((number, packet)) = written.next_packet().unwrap() {
        counted[(number - 1) as usize] += 1;
        if number == 2 {
            let frame = packet.frames.iter().next().unwrap();
            assert_eq!(frame, &aac[counted[1] - 1][7..]);
        }
    }
    assert_eq!(counted, [ac3.len(), aac.len()]);
    // nothing of the job's scratch is left beside the output
    let left: Vec<String> = (std::fs::read_dir(&dir).unwrap())
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("remuxkit-tmp"))
        .collect();
    assert_eq!(left, Vec::<String>::new());

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare AC-3 file goes through the probe, the plan, ffmpeg's pipe and
/// the muxer. The bytes after its last frame are left out, and the job
/// warns of how many there were. So are the bytes ahead of the first frame
/// of another file, which ffmpeg gives as a packet of their own [measured].
/// Each output holds the tone's frames and nothing else, as mkvmerge writes
/// them, and verifies
#[tokio::test]
async fn bytes_of_an_ac3_file_that_hold_no_frame_are_left_out_as_mkvmerge_leaves_them_out() {
    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("sound-no-frame");
    let tone = dir.join("tone.ac3");
    let tone_text = tone.to_string_lossy().into_owned();
    let sine = "sine=frequency=440:sample_rate=48000:duration=1";
    let encode = [
        "-v", "error", "-f", "lavfi", "-i", sine, "-ac", "2", "-c:a", "ac3",
    ];
    testing::run_tool(
        &tools.ffmpeg,
        &[&encode[..], &["-f", "ac3", &tone_text]].concat(),
    );
    let frames = std::fs::read(&tone).unwrap();
    let no_frame: Vec<u8> = b"no frame here, "
        .iter()
        .copied()
        .cycle()
        .take(500)
        .collect();

    for (name, file) in [
        ("after.ac3", [&frames[..], &no_frame].concat()),
        ("ahead.ac3", [&no_frame[..], &frames].concat()),
    ] {
        let input = dir.join(name);
        std::fs::write(&input, file).unwrap();
        let info = probe::probe_with(&tools, &input).await.unwrap();
        let output = dir.join(format!("{name}.mkv"));
        let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

        let mut running = job::run(&tools, &spec);
        let mut events = Vec::new();
        while let Some(event) = running.events.recv().await {
            events.push(event);
        }
        let report = running.wait().await.unwrap();

        assert!(
            matches!(report.verification, Verification::Clean),
            "{name}: {:?}",
            report.verification
        );
        let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
        let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
        assert!(muxing_app.starts_with("muxkit "), "{name}: {muxing_app}");
        let warned = |event: &JobEvent| match event {
            JobEvent::Warning(warning) => warning.contains("500 bytes"),
            _ => false,
        };
        assert!(events.iter().any(warned), "{name}: {events:?}");
        let mut written_frames = Vec::new();
        while let Some((_, packet)) = written.next_packet().unwrap() {
            written_frames.extend(packet.frames.iter().map(<[u8]>::to_vec));
        }
        // a frame of 192 kbit/s at 48 kHz takes 384 words (ATSC A/52)
        assert!(
            written_frames.iter().all(|frame| frame.len() == 768),
            "{name}"
        );
        assert!(
            written_frames.concat() == frames,
            "{name}: the tone's frames"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// An AVI file of three seconds of H.264 without B frames joined to a
/// second with them goes through ffmpeg's pipe into remuxkit's muxer, and
/// verifies. Its 100 frames each take the place of a chunk, by the order
/// they are shown in: 40 ms apart from 0 when sorted by time
#[tokio::test]
async fn an_avi_with_b_frames_after_frames_without_them_is_written_by_the_muxer() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("avi-joined");
    let input = dir.join("in.avi");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-pictures/h264-joined.avi");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("avi"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let report = job::run(&tools, &spec).wait().await.unwrap();

    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let mut times = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        times.push(packet.time);
    }
    let decoded_order = times.windows(2).any(|pair| pair[1] < pair[0]);
    assert!(
        decoded_order,
        "the B pictures go out ahead of the frames shown before them"
    );
    times.sort();
    let frames: Vec<Duration> = (0..100).map(|n| Duration::from_millis(40 * n)).collect();
    assert_eq!(times, frames);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare HEVC stream of open GOPs goes through the probe, the plan,
/// remuxkit's framer and the muxer, and verifies. Its 48 frames come out
/// with its two keyframes flagged, each frame at its count of frames: half
/// of the SPS's 41,708,333 ns cut to a nanosecond, twice, to the nearest
/// millisecond of the output
#[tokio::test]
async fn a_bare_hevc_stream_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("bare-hevc");
    let input = dir.join("in.hevc");
    let x265 = "keyint=24:min-keyint=24:open-gop=1:bframes=4:log-level=error";
    let output_options = ["-x265-params", x265, "-f", "hevc"];
    testing::hevc_source(&tools.ffmpeg, &[], &output_options, &input);
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("hevc"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let lasts = written.tracks()[0].default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(41_708_333)));
    let mut times = Vec::new();
    let mut keyframes = 0;
    while let Some((_, packet)) = written.next_packet().unwrap() {
        times.push(packet.time);
        keyframes += usize::from(packet.keyframe);
    }
    assert_eq!((times.len(), keyframes), (48, 2));
    times.sort();
    for (k, time) in times.iter().enumerate() {
        let millis = (k as u64 * 41_708_332 + 500_000) / 1_000_000;
        assert_eq!(*time, Duration::from_millis(millis), "frame {k}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// An IVF file of AV1 goes through the probe, the plan, remuxkit's IVF
/// reader and the muxer, in the muxer's one step. libsvtav1 encodes two
/// seconds of picture at 25 fps. Each frame lies at its frame header's
/// time, 40 ms a frame, and the entry states that frame as the
/// DefaultDuration. The first frame is a keyframe. The job verifies clean
#[tokio::test]
async fn an_ivf_file_of_av1_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("ivf");
    let input = dir.join("in.ivf");
    // the encoder writes its settings to the terminal at any other level
    let status = (tools.ffmpeg.command())
        .env("SVT_LOG", "1")
        .args(["-v", "error", "-y", "-f", "lavfi"])
        .args(["-i", "testsrc2=duration=2:size=320x240:rate=25"])
        .args(["-c:v", "libsvtav1", "-preset", "11", "-f", "ivf"])
        .arg(&input)
        .status()
        .await
        .expect("ffmpeg launches");
    assert!(status.success(), "ffmpeg encodes the IVF file");
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("ivf"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let entry = written.tracks()[0].clone();
    assert_eq!(entry.child(muxkit::id::CODEC_ID), Some(&b"V_AV1"[..]));
    assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
    let mut frames = 0u64;
    while let Some((_, packet)) = written.next_packet().unwrap() {
        assert_eq!(
            packet.time,
            Duration::from_millis(40 * frames),
            "frame {frames}"
        );
        assert!(
            packet.keyframe || frames > 0,
            "the first frame is a keyframe"
        );
        frames += 1;
    }
    assert_eq!(frames, 50);

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare H.264 stream of open GOPs goes through the probe, the plan,
/// remuxkit's framer and the muxer, and verifies. The probe reads its first
/// SPS: a count of type 0, of frames alone. Its 48 frames come out with
/// the four keyframes that mkvmerge flags [measured], each frame at its
/// count of frames: two fields of 1001/48000 s, each cut to a nanosecond,
/// to the nearest millisecond. The DefaultDuration is mkvmerge's, the
/// whole nanoseconds of a frame at 24000/1001 a second
#[tokio::test]
async fn a_bare_h264_stream_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::probe::H264FirstSps;

    let tools = verified_tools().await;
    let dir = test_dir("bare-h264");
    let input = dir.join("in.h264");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bare-h264/open-gop.h264");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("h264"));
    let first_sps = H264FirstSps {
        pic_order_cnt_type: 0,
        frames_alone: true,
    };
    assert_eq!(info.container.h264_first_sps, Some(first_sps));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let entry = written.tracks()[0].clone();
    assert_eq!(
        entry.child(muxkit::id::CODEC_ID),
        Some(&b"V_MPEG4/ISO/AVC"[..])
    );
    let lasts = entry.default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(41_708_333)));
    let mut times = Vec::new();
    let mut keyframes = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        if packet.keyframe {
            keyframes.push(times.len());
        }
        times.push(packet.time);
    }
    assert_eq!(times.len(), 48);
    assert_eq!(keyframes, [0, 9, 21, 36]);
    times.sort();
    for (k, time) in times.iter().enumerate() {
        let millis = (k as u64 * 41_708_332 + 500_000) / 1_000_000;
        assert_eq!(*time, Duration::from_millis(millis), "frame {k}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// A SubRip file in UTF-16 borrowed beside a film goes through the probe,
/// the plan, ffmpeg's pipe of a copy of its text in UTF-8, and the muxer.
/// Each cue is whole in UTF-8, with mkvmerge's line ends and without the
/// coordinates of its time line, as mkvmerge writes the file [measured].
/// The copy is gone after the job
#[tokio::test]
async fn a_subrip_file_in_utf16_borrowed_beside_a_film_is_written_by_the_muxer() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::probe::TextEncoding;

    let tools = verified_tools().await;
    let dir = test_dir("subrip-utf16");
    let input = synthesize(&tools.ffmpeg, &dir).await;
    let subs = dir.join("subs.srt");
    let cues = "1\r\n00:00:00,500 --> 00:00:01,000 X1:10 X2:20 Y1:30 Y2:40\r\n\
                \u{E4}rger \u{20AC}\r\n\u{65E5}\u{672C} line\r\n\r\n\
                2\r\n00:00:01,200 --> 00:00:01,800\r\n\u{C9}t\u{E9}\r\n";
    let units = cues.encode_utf16().flat_map(u16::to_le_bytes);
    let in_utf16: Vec<u8> = [0xFF, 0xFE].into_iter().chain(units).collect();
    std::fs::write(&subs, in_utf16).unwrap();
    let probes = [
        probe::probe_with(&tools, &input).await.unwrap(),
        probe::probe_with(&tools, &subs).await.unwrap(),
    ];
    assert_eq!(probes[1].container.format.as_deref(), Some("srt"));
    assert_eq!(probes[1].container.text_encoding, Some(TextEncoding::Utf16));
    let output = dir.join("out.mkv");
    let mut spec = RemuxSpec::keeping_all(&probes[0], input.clone(), output.clone());
    spec.extras = vec![subs];
    borrow_all(&mut spec, 1, &probes[1]);

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let mut cues_out = Vec::new();
    while let Some((number, packet)) = written.next_packet().unwrap() {
        if number == 4 {
            let text = packet.frames.iter().collect::<Vec<_>>().concat();
            cues_out.push((packet.time, String::from_utf8(text).unwrap()));
        }
    }
    let cue = |millis, text: &str| (Duration::from_millis(millis), text.to_owned());
    assert_eq!(
        cues_out,
        [
            cue(500, "\u{E4}rger \u{20AC}\r\n\u{65E5}\u{672C} line"),
            cue(1200, "\u{C9}t\u{E9}"),
        ]
    );
    // the input, the extra and the output
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);

    let _ = std::fs::remove_dir_all(&dir);
}

/// An Ogg file of Opus goes through the probe, the plan, ffmpeg's pipe and
/// the muxer, and verifies. libopus writes packets of 20 ms, and packet `n`
/// lies at `n` × 20 ms, as mkvmerge times it. A second at 48 kHz and the
/// pre-skip are padded out to 51 packets, so the last block states its
/// DiscardPadding. The DATE comment is a tag DATE_RECORDED, as mkvmerge
/// writes it
#[tokio::test]
async fn an_ogg_file_of_opus_is_written_by_the_muxer_packet_by_packet() {
    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("ogg-opus");
    let input = dir.join("in.opus");
    let input_text = input.to_string_lossy().into_owned();
    let sine = "sine=frequency=440:sample_rate=48000:duration=1";
    let encode = [
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        sine,
        "-ac",
        "2",
        "-c:a",
        "libopus",
        "-metadata",
        "DATE=2001",
        "-f",
        "ogg",
    ];
    testing::run_tool(&tools.ffmpeg, &[&encode[..], &[&input_text]].concat());
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("ogg"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let uid = written.tracks()[0].uid().unwrap();
    let tags = written.tags().unwrap().simple_tags_of_track(uid);
    assert!(
        tags.contains(&("DATE_RECORDED".to_owned(), "2001".to_owned())),
        "{tags:?}"
    );
    let scale = u128::from(written.info().timestamp_scale);
    let mut packets = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        let counted = packets.len() as u128 * 20_000_000;
        let off = packet.time.as_nanos().abs_diff(counted);
        assert!(
            off <= scale / 2,
            "packet {} lies {off} ns from its count",
            packets.len()
        );
        packets.push(packet.discard_padding);
    }
    assert_eq!(packets.len(), 51);
    assert!(packets.last().unwrap().is_some_and(|padding| padding > 0));

    let _ = std::fs::remove_dir_all(&dir);
}

/// A Blu-ray's LPCM of 16 bits goes through the probe, the plan, ffmpeg's
/// pipe and the muxer, beside AC-3 that is copied. The probe reads the
/// sample format ffmpeg's decoder gives, and the pipe writes the LPCM as
/// PCM. mkvmerge writes it as `A_PCM/INT/LIT` in blocks of 40 ms, the
/// samples little-endian [measured]. A packet of LPCM holds a header of 4
/// bytes, which states stereo (3), 48 kHz (1) and 16 bits (1), and the
/// samples big-endian (`libavcodec/pcm-bluray.c`)
#[tokio::test]
async fn a_bluray_transport_stream_with_lpcm_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;
    use remuxkit_core::testing::{
        TS_AC3, TS_LPCM, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TsStream, TsUnit,
        ffmpeg_to_file, hdmv_mpeg_ts,
    };

    let tools = verified_tools().await;
    let dir = test_dir("bluray-lpcm");
    let tone = "sine=frequency=440:sample_rate=48000:duration=1";
    let ac3 = ffmpeg_to_file(
        &dir,
        "tone.ac3",
        &[
            "-f", "lavfi", "-i", tone, "-ac", "2", "-c:a", "ac3", "-b:a", "192k", "-f", "ac3",
        ],
    );
    let bytes = std::fs::read(ac3).unwrap();
    let start = 10 * TS_TICKS_PER_SECOND;
    let ac3 = TsStream {
        pid: 0x1101,
        stream_type: TS_AC3,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: (bytes.chunks(768).enumerate())
            .map(|(n, frame)| TsUnit::at(start + n as u64 * 2880, frame.to_vec()))
            .collect(),
    };
    // packets of 5 ms, 240 samples of each channel, 450 ticks apart
    let sample = |channel: usize, n: usize| (channel as i16 + 1) * 1000 + (n % 500) as i16;
    let packet = |first: usize| {
        let mut out = vec![0x03, 0xC0, 3 << 4 | 1, 1 << 6];
        for n in first..first + 240 {
            out.extend(
                [0, 1]
                    .map(|channel| sample(channel, n).to_be_bytes())
                    .concat(),
            );
        }
        out
    };
    let lpcm = TsStream {
        pid: 0x1100,
        stream_type: TS_LPCM,
        stream_id: TS_PRIVATE_STREAM_1,
        language: None,
        units: (0..200)
            .map(|n| TsUnit::at(start + n as u64 * 450, packet(n * 240)))
            .collect(),
    };
    let input = dir.join("in.m2ts");
    std::fs::write(&input, hdmv_mpeg_ts(&[lpcm, ac3])).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let codec_id = written.tracks()[0]
        .child(muxkit::id::CODEC_ID)
        .map(<[u8]>::to_vec);
    assert_eq!(codec_id.as_deref(), Some(&b"A_PCM/INT/LIT"[..]));
    let mut blocks = Vec::new();
    let mut pcm = Vec::new();
    while let Some((number, packet)) = written.next_packet().unwrap() {
        if number == 1 {
            blocks.push(packet.time);
            pcm.extend(packet.frames.iter().flatten().copied());
        }
    }
    // to the millisecond: the output counts in the ticks of its sound
    let millis = |time: &Duration| (time.as_micros() + 500) / 1000;
    let expected: Vec<u128> = (0..25).map(|n| 40 * n).collect();
    assert_eq!(blocks.iter().map(millis).collect::<Vec<_>>(), expected);
    let samples = (0..48_000).flat_map(|n| [sample(0, n), sample(1, n)]);
    let expected: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    assert!(pcm == expected, "the samples differ");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A bare MPEG-2 stream goes through the probe, the plan, ffmpeg's pipe and
/// the muxer. The probe reads that it starts with a sequence header and an
/// I picture. The fixture's 13 frames at 30000/1001 a second are flagged
/// for 3:2 pulldown. A frame that repeats its first field lasts three
/// fields, 50050000 ns, and the others two, 33366666 ns. In the order they
/// are shown, by their temporal_reference, each lies where the one before
/// ends. In the order they are decoded they lie at the milliseconds below,
/// as mkvmerge writes them [measured, mkvmerge v100]
#[tokio::test]
async fn a_bare_mpeg2_stream_is_written_by_the_muxer_and_verifies() {
    use std::time::Duration;

    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("bare-mpeg2");
    let input = dir.join("in.m2v");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-pictures/pulldown.m2v");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("mpegvideo"));
    assert!(info.container.mpeg_video_starts_at_an_i_picture);
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let entry = written.tracks()[0].clone();
    assert_eq!(entry.child(muxkit::id::CODEC_ID), Some(&b"V_MPEG2"[..]));
    let lasts = entry.default_duration();
    assert_eq!(lasts, Some(Duration::from_nanos(33_366_666)));
    let mut times = Vec::new();
    let mut stated = Vec::new();
    let mut keyframes = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        if packet.keyframe {
            keyframes.push(times.len());
        }
        times.push(packet.time);
        stated.push(packet.keep_duration.then_some(packet.duration).flatten());
    }
    let millis = [0, 133, 50, 83, 250, 167, 217, 384, 300, 334, 500, 417, 467];
    assert_eq!(times, millis.map(Duration::from_millis));
    assert_eq!(keyframes, [0, 10]);
    let three_fields = Some(Duration::from_millis(50));
    let repeats = [0, 3, 4, 5, 9, 10, 11];
    let expected: Vec<Option<Duration>> = (0..13)
        .map(|k| three_fields.filter(|_| repeats.contains(&k)))
        .collect();
    assert_eq!(stated, expected);

    let _ = std::fs::remove_dir_all(&dir);
}

/// An Ogg file of Vorbis goes through the probe, the plan, ffmpeg's pipe and
/// the muxer, and verifies. The fixture holds 72 packets (`tests/fixtures/
/// README.md`, "Piped Ogg"). mkvmerge's packet 0 lies at 0, and no block
/// states a DiscardPadding. The last block states its duration
#[tokio::test]
async fn an_ogg_file_of_vorbis_is_written_by_the_muxer_packet_by_packet() {
    use muxkit::MatroskaFile;

    let tools = verified_tools().await;
    let dir = test_dir("ogg-vorbis");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-ogg/clicks.ogg");
    let input = dir.join("in.ogg");
    std::fs::copy(fixture, &input).unwrap();
    let info = probe::probe_with(&tools, &input).await.unwrap();
    assert_eq!(info.container.format.as_deref(), Some("ogg"));
    let output = dir.join("out.mkv");
    let spec = RemuxSpec::keeping_all(&info, input.clone(), output.clone());

    let mut running = job::run(&tools, &spec);
    let mut events = Vec::new();
    while let Some(event) = running.events.recv().await {
        events.push(event);
    }
    let report = running.wait().await.unwrap();
    assert!(
        matches!(report.outcome, JobOutcome::Success),
        "{:?}",
        report.outcome
    );
    assert!(
        matches!(report.verification, Verification::Clean),
        "{:?}",
        report.verification
    );
    assert_eq!(steps_announced(&events), [0], "the muxer's step");

    let mut written = MatroskaFile::open(std::fs::File::open(&output).unwrap()).unwrap();
    let muxing_app = written.info().muxing_app.clone().unwrap_or_default();
    assert!(muxing_app.starts_with("muxkit "), "{muxing_app}");
    let mut packets = Vec::new();
    while let Some((_, packet)) = written.next_packet().unwrap() {
        assert_eq!(packet.discard_padding, None);
        packets.push((packet.time, packet.duration));
    }
    assert_eq!(packets.len(), 72);
    assert_eq!(packets[0].0, std::time::Duration::ZERO);
    assert!(
        packets.last().unwrap().1.is_some(),
        "the last block's duration"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
