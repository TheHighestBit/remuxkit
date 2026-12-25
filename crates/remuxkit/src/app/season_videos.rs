//! Tests of what the pane of the video tracks does to the files of a season

use std::path::PathBuf;
use std::sync::Arc;

use iced::widget::text_editor::{Action, Edit};
use remuxkit_core::bulk::DvGoal;
use remuxkit_core::encoder_parameters::{SavedSet, read_line, table_of};
use remuxkit_core::ops::{ParameterTrial, TriedTrack};
use remuxkit_core::probe::{BitstreamInfo, Hdr10Info, HdrFormat, Track, TrackKind};
use remuxkit_core::spec::{
    ActiveArea, DolbyVision, EncoderSettings, ExtractRef, FelUse, Hdr10Plus, Intents, PeakSource,
    RemuxSpec, RpuSource, ScaleToFit, TrackRef, VideoCodec, VideoEncode, VideoEncoder,
};
use remuxkit_core::testing::{audio, brighter_fel, dolby_vision_7, hdr10, video};
use remuxkit_core::tools::Tools;

use super::seasons::{TO_81, season, send, session, set_goal, target, will_change};
use super::{App, Message};
use crate::bulk::{self};
use crate::files::{Container, FileId, JobState, LineTrial, LineTrialState};
use crate::workbench::{self, ActiveAreaPick, EncodeOnPick, Luminance, Side, VideoEdit};

fn in_pane(app: &mut App, message: workbench::Message) {
    send(app, bulk::Message::Pane(message));
}

/// Does `edit` in the pane of the video tracks
fn edit_videos(app: &mut App, edit: VideoEdit) {
    send(
        app,
        bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
    );
    let any = TrackRef::input(0);
    in_pane(app, workbench::Message::VideoEdit(any, edit));
}

/// Opens `file` alone, sends these, and goes back to the others
fn alone(app: &mut App, file: FileId, messages: impl IntoIterator<Item = workbench::Message>) {
    let _ = app.update(Message::Select(file));
    for message in messages {
        let _ = app.update(Message::Workbench(message));
    }
    let _ = app.update(Message::BackToSelection);
}

/// The encode of the video track `track` of `file`
fn encode(app: &App, file: FileId, track: u64) -> Option<VideoEncode> {
    let spec = &session(app, file).edits().spec;

    (spec.transform(TrackRef::input(track))).and_then(Intents::video_encode)
}

fn specs(app: &App, files: &[FileId]) -> Vec<RemuxSpec> {
    let specs = files.iter().map(|file| &session(app, *file).edits().spec);

    specs.cloned().collect()
}

/// An HEVC track with a picture of this size
fn picture(id: u32, width: u32, height: u32) -> Track {
    let mut track = hdr10(id);
    if let Track::Video(video) = &mut track {
        (video.width, video.height) = (width, height);
    }

    track
}

#[test]
fn every_kept_video_track_is_encoded_in_each_file() {
    let (mut app, ids) = season(&[
        vec![video(0), audio(1)],
        vec![audio(0), video(1)],
        vec![video(0), video(1), video(2)],
    ]);
    send(
        &mut app,
        bulk::Message::Ignore(vec![(ids[2], TrackRef::input(2))], true),
    );
    let exclude = workbench::Message::Toggle(TrackRef::input(1));
    alone(&mut app, ids[2], [exclude]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Codec(VideoCodec::Av1, None));
    edit_videos(&mut app, VideoEdit::Quality(30));

    let set = |app: &App| {
        [(0, 0), (1, 1), (2, 0), (2, 1), (2, 2)].map(|(file, track)| {
            let encode = encode(app, ids[file], track)?;
            Some((encode.codec, encode.settings.quality()?))
        })
    };
    let av1 = Some((VideoCodec::Av1, 30));
    assert_eq!(set(&app), [av1, av1, av1, None, None]);

    // the same presses again change nothing
    let before = specs(&app, &ids);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Codec(VideoCodec::Av1, None));
    edit_videos(&mut app, VideoEdit::Quality(30));
    assert_eq!(specs(&app, &ids), before);

    send(&mut app, bulk::Message::Undo);
    let start = Some((VideoCodec::Av1, 25));
    assert_eq!(set(&app), [start, start, start, None, None]);
}

#[test]
fn a_file_with_a_job_is_not_encoded() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)], vec![video(0)]]);
    app.files.get_mut(ids[0]).unwrap().job = Some(JobState::Queued(Tools::default()));
    app.files.get_mut(ids[1]).unwrap().job = Some(crate::files::failed_job());
    edit_videos(&mut app, VideoEdit::Encode(true));
    let encoded = [0, 1, 2].map(|at| encode(&app, ids[at], 0).is_some());
    assert_eq!(encoded, [false, false, true]);
}

#[test]
fn a_size_makes_no_picture_larger() {
    let (mut app, ids) = season(&[vec![picture(0, 3840, 2160)], vec![picture(0, 1280, 720)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    let full_hd = ScaleToFit {
        width: 1920,
        height: 1080,
    };
    edit_videos(&mut app, VideoEdit::Scale(Some(full_hd)));
    let scales = [0, 1].map(|at| encode(&app, ids[at], 0).unwrap().scale);
    assert_eq!(scales, [Some(full_hd), None]);
}

#[test]
fn the_goal_stands_beside_an_encode() {
    let (mut app, ids) = season(&[vec![dolby_vision_7(0)], vec![dolby_vision_7(0)]]);
    set_goal(&mut app, Some(DvGoal::of(TO_81)));
    edit_videos(&mut app, VideoEdit::Encode(true));
    assert_eq!(
        [target(&app, ids[0]), target(&app, ids[1])],
        [Some(TO_81); 2]
    );
    assert!(session(&app, ids[0]).plan().errors.is_empty());

    edit_videos(&mut app, VideoEdit::Encode(false));
    assert_eq!(
        [target(&app, ids[0]), target(&app, ids[1])],
        [Some(TO_81); 2]
    );
    assert_eq!(encode(&app, ids[0], 0), None);
}

#[test]
fn an_encoder_is_picked_for_every_file_and_the_next_encode() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    let gpu = EncodeOnPick {
        encoder: VideoEncoder::Nvenc,
        gpu: Some("GPU".to_owned()),
        codecs: vec![(VideoCodec::Hevc, 24)],
    };
    let any = TrackRef::input(0);
    in_pane(
        &mut app,
        workbench::Message::PickEncodeOn(any, gpu.clone(), None),
    );
    let encoders = [0, 1].map(|at| encode(&app, ids[at], 0).unwrap().encoder);
    assert_eq!(encoders, [VideoEncoder::Nvenc; 2]);
    assert_eq!(app.workbench.encode_start().on, gpu);
    assert_eq!(
        app.tools.encode_gpus.get(&VideoEncoder::Nvenc),
        gpu.gpu.as_ref()
    );
}

/// The line of parameters of `file` as it was typed, and the value it gives
/// the parameter `crf`
fn line(app: &App, file: FileId) -> (Option<String>, Option<String>) {
    let edits = session(app, file).edits();
    let typed = edits.typed_line(TrackRef::input(0));
    let crf = encode(app, file, 0).and_then(|encode| match encode.settings {
        EncoderSettings::Expert { parameters, .. } => parameters.value_of("crf").map(str::to_owned),
        EncoderSettings::Simple { .. } => None,
    });

    (typed.map(|typed| typed.text.clone()), crf)
}

/// Types `text` over the line of parameters in the pane
fn type_line(app: &mut App, text: &str) {
    let any = TrackRef::input(0);
    let paste = Action::Edit(Edit::Paste(Arc::new(text.to_owned())));
    for action in [Action::SelectAll, paste] {
        in_pane(app, workbench::Message::EncoderLine(any, action));
    }
}

#[test]
fn a_line_that_is_typed_is_the_line_of_every_file() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)], vec![video(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Expert(true, None));
    type_line(&mut app, "--preset slow --crf 17");
    let typed = (
        Some("--preset slow --crf 17".to_owned()),
        Some("17".to_owned()),
    );
    let lines = |app: &App| [0, 1, 2].map(|at| line(app, ids[at]));
    assert_eq!(lines(&app), [typed.clone(), typed.clone(), typed.clone()]);

    // a line that does not read holds every file back
    type_line(&mut app, "--crf");
    assert!(
        ids.iter()
            .all(|id| !session(&app, *id).plan().errors.is_empty())
    );

    // lines that differ make an empty field, and what is typed there is the
    // line of them all
    type_line(&mut app, "--crf 17");
    let any = TrackRef::input(0);
    let pane = workbench::Message::Processing(Some(any.into()));
    let other = workbench::Message::TakeSet(any, set("--crf 30"));
    alone(&mut app, ids[1], [pane, other]);
    assert_eq!(line(&app, ids[1]).1.as_deref(), Some("30"));
    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
    );
    assert_eq!(
        line(&app, ids[0]).1.as_deref(),
        Some("17"),
        "until it is typed"
    );
    type_line(&mut app, "--crf 20");
    let crf = lines(&app).map(|(_, crf)| crf);
    assert_eq!(crf, [(); 3].map(|()| Some("20".to_owned())));
}

/// A saved set of this line of x265
fn set(line: &str) -> SavedSet {
    let table = table_of(VideoCodec::Hevc, VideoEncoder::Cpu).unwrap();

    SavedSet::new("mine", table, read_line(table, line).unwrap()).unwrap()
}

#[test]
fn a_saved_set_becomes_the_line_of_every_file() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Expert(true, None));
    let any = TrackRef::input(0);
    in_pane(&mut app, workbench::Message::TakeSet(any, set("--crf 19")));
    let crf = [0, 1].map(|at| line(&app, ids[at]).1);
    assert_eq!(crf, [(); 2].map(|()| Some("19".to_owned())));
}

/// The trials of the lines of `files`: who tries, and who waits for another
fn trials(app: &App, files: &[FileId]) -> Vec<Option<bool>> {
    let trial = |file: &FileId| app.files.get(*file)?.line_trial.as_ref();
    let tries = |trial: &LineTrial| !matches!(trial.state, LineTrialState::Awaited);

    files.iter().map(|file| trial(file).map(tries)).collect()
}

#[test]
fn a_line_is_tried_once_for_the_files_that_are_alike() {
    let (mut app, ids) = season(&[
        vec![picture(0, 3840, 2160)],
        vec![audio(0), picture(1, 3840, 1608)],
        vec![picture(0, 1920, 1080)],
        vec![picture(0, 3840, 2160)],
    ]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Expert(true, None));
    type_line(&mut app, "--crf 17");
    let own = [Some(true), Some(false), Some(true), Some(false)];
    assert_eq!(trials(&app, &ids), own);
    assert!(will_change(&app).is_empty(), "the lines are not tried yet");

    // the first file's result is that of the others, under their own tracks
    let turn = app.files.get(ids[0]).unwrap().line_trial_turns;
    let refused = |track| TriedTrack {
        track: TrackRef::input(track),
        encoder: "x265",
        trial: ParameterTrial::Refused {
            reasons: vec!["no".to_owned()],
        },
    };
    let _ = app.update(Message::LineStill(ids[0], turn));
    let _ = app.update(Message::LinesTried(ids[0], turn, Ok(vec![refused(0)])));
    let refusals = |at: usize| app.files.get(ids[at]).unwrap().line_refusals();
    assert_eq!(refusals(3), [refused(0).refusal().unwrap().to_string()]);
    assert_eq!(refusals(1), [refused(1).refusal().unwrap().to_string()]);
    assert!(refusals(2).is_empty(), "its own trial has yet to run");
}

#[test]
fn a_file_with_a_line_of_its_own_tries_it_itself() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Expert(true, None));
    let any = TrackRef::input(0);
    let pane = workbench::Message::Processing(Some(any.into()));
    let other = workbench::Message::TakeSet(any, set("--crf 30"));
    alone(&mut app, ids[1], [pane, other]);
    assert_eq!(trials(&app, &ids), [Some(true); 2]);

    // the file whose trial was awaited leaves, and the other tries
    type_line_in_all(&mut app, "--crf 20");
    assert_eq!(trials(&app, &ids), [Some(true), Some(false)]);
    let _ = app.update(Message::Remove(ids[0]));
    assert_eq!(trials(&app, &ids[1..]), [Some(true)]);
}

fn type_line_in_all(app: &mut App, text: &str) {
    send(
        app,
        bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
    );
    type_line(app, text);
}

/// The crop's top and bottom of the encode of the first track of each of
/// `files`
fn bars(app: &App, files: &[FileId]) -> Vec<Option<[u16; 2]>> {
    let crop = |file: &FileId| encode(app, *file, 0)?.crop;

    (files.iter())
        .map(|file| crop(file).map(|crop| [crop.top, crop.bottom]))
        .collect()
}

#[test]
fn an_encode_of_videos_that_go_by_order_waits_for_an_answer() {
    let file = || vec![picture(0, 1280, 720), picture(1, 1280, 720)];
    let (mut app, ids) = season(&[file(), file(), file()]);
    let second = |file: &FileId| (*file, TrackRef::input(1));
    let row = Some(ids.iter().map(second).collect());
    let kind = TrackKind::Video;
    let encode_on = || {
        let edit = VideoEdit::Encode(true);
        bulk::Message::Pane(workbench::Message::VideoEdit(TrackRef::input(1), edit))
    };
    let encoded = |app: &App| -> Vec<bool> {
        (ids.iter())
            .map(|file| encode(app, *file, 1).is_some())
            .collect()
    };

    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope { kind, row }),
    );
    send(&mut app, encode_on());
    assert!(app.bulk.waits());
    assert_eq!(encoded(&app), [false; 3]);
    // what the pane said is given up with the pane
    in_pane(&mut app, workbench::Message::Processing(None));
    assert!(!app.bulk.waits());

    let row = Some(ids.iter().map(second).collect());
    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope { kind, row }),
    );
    send(&mut app, encode_on());
    send(&mut app, bulk::Message::Order(bulk::OrderAnswer::All));
    assert_eq!(encoded(&app), [true; 3]);
    assert!(encode(&app, ids[0], 0).is_none());
    // one answer is enough
    let cropped = VideoEdit::CropSide(Side::Top, 20);
    in_pane(
        &mut app,
        workbench::Message::VideoEdit(TrackRef::input(1), cropped),
    );
    assert!(!app.bulk.waits());
    send(&mut app, bulk::Message::Undo);
    send(&mut app, bulk::Message::Undo);
    assert_eq!(encoded(&app), [false; 3]);
}

#[test]
fn the_detection_of_one_file_ends_with_the_encode_that_undo_takes_back() {
    let uhd = || vec![picture(0, 3840, 2160)];
    let (mut app, ids) = season(&[uhd(), uhd()]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    // `Detect` is pressed in the view of the first file alone
    let track = TrackRef::input(0);
    send(&mut app, bulk::Message::Open(ids[0]));
    let _ = app.update(Message::Workbench(workbench::Message::DetectCrop(track)));
    let _ = app.update(Message::BackToSelection);
    assert!(app.files.get(ids[0]).unwrap().detecting_crop());

    send(&mut app, bulk::Message::Undo);
    assert!(encode(&app, ids[0], 0).is_none());
    assert!(!app.files.get(ids[0]).unwrap().detecting_crop());
}

#[test]
fn a_typed_crop_is_cut_off_every_picture_whatever_its_size() {
    let (mut app, ids) = season(&[
        vec![picture(0, 3840, 2160)],
        vec![picture(0, 1920, 1080)],
        vec![picture(0, 3840, 2160)],
    ]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::CropSide(Side::Top, 138));
    edit_videos(&mut app, VideoEdit::CropSide(Side::Bottom, 138));
    assert_eq!(bars(&app, &ids), [Some([138; 2]); 3]);
}

/// The Dolby Vision set of the first track of each of `files`
fn dolby_vision_sets(app: &App, files: &[FileId]) -> Vec<Option<DolbyVision>> {
    let set = |file: &FileId| {
        let spec = &session(app, *file).edits().spec;
        let video = spec
            .transform(TrackRef::input(0))
            .and_then(Intents::video)?;
        video.dolby_vision.clone()
    };

    files.iter().map(set).collect()
}

#[test]
fn an_edit_of_the_rpus_reaches_the_files_that_have_them() {
    let (mut app, ids) = season(&[
        vec![dolby_vision_7(0)],
        vec![hdr10(0)],
        vec![dolby_vision_7(0)],
    ]);
    edit_videos(&mut app, VideoEdit::Area(ActiveAreaPick::Crop));
    let edited = Some(DolbyVision {
        active_area: Some(ActiveArea::Crop),
        ..DolbyVision::default()
    });
    assert_eq!(
        dolby_vision_sets(&app, &ids),
        [edited.clone(), None, edited]
    );
    assert_eq!(will_change(&app), [ids[0], ids[2]]);

    // the goal and the edit stand beside each other, in either order
    set_goal(&mut app, Some(DvGoal::of(TO_81)));
    let both = Some(DolbyVision {
        active_area: Some(ActiveArea::Crop),
        target: TO_81,
        ..DolbyVision::default()
    });
    assert_eq!(dolby_vision_sets(&app, &ids), [both.clone(), None, both]);
    edit_videos(&mut app, VideoEdit::Area(ActiveAreaPick::Keep));
    assert_eq!(target(&app, ids[0]), Some(TO_81));

    // without a goal and an edit there is nothing left to do
    set_goal(&mut app, None);
    assert_eq!(dolby_vision_sets(&app, &ids), [None, None, None]);
    assert!(will_change(&app).is_empty());
}

#[test]
fn the_switch_of_dolby_vision_does_what_that_of_one_file_does() {
    let p7 = || vec![dolby_vision_7(0)];
    let (mut app, ids) = season(&[p7(), p7(), p7()]);
    let track = TrackRef::input(0);
    let switch = |on| VideoEdit::DolbyVision(on);
    let alone_sent = |app: &mut App, edits: Vec<VideoEdit>| {
        let messages = edits
            .into_iter()
            .map(|edit| workbench::Message::VideoEdit(track, edit));
        alone(app, ids[2], messages);
    };

    // the last file is edited alone, and the others together. It is ignored
    send(&mut app, bulk::Message::Ignore(vec![(ids[2], track)], true));
    for edits in [
        vec![switch(true)],
        vec![VideoEdit::Area(ActiveAreaPick::Crop)],
        vec![VideoEdit::Encode(true)],
        vec![switch(false)],
        vec![VideoEdit::Encode(false)],
        vec![switch(true), switch(false)],
    ] {
        for edit in &edits {
            edit_videos(&mut app, edit.clone());
        }
        alone_sent(&mut app, edits.clone());
        let [first, second, alone] = &dolby_vision_sets(&app, &ids)[..] else {
            unreachable!("three files")
        };
        assert_eq!([first, second], [alone, alone], "{edits:?}");
    }
    assert!(will_change(&app).is_empty());
}

#[test]
fn an_edit_of_the_rpus_outlives_the_encode_and_its_conversion_does_not() {
    let (mut app, ids) = season(&[vec![dolby_vision_7(0)], vec![dolby_vision_7(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    assert_eq!(
        target(&app, ids[0]),
        Some(TO_81),
        "an encode writes one layer"
    );
    edit_videos(&mut app, VideoEdit::Area(ActiveAreaPick::Crop));
    edit_videos(&mut app, VideoEdit::Encode(false));
    let edited = Some(DolbyVision {
        active_area: Some(ActiveArea::Crop),
        ..DolbyVision::default()
    });
    assert_eq!(dolby_vision_sets(&app, &ids), [edited.clone(), edited]);
}

#[test]
fn an_encode_converts_no_profile_for_good_after_an_edit_of_the_rpus() {
    let file = || vec![dolby_vision_7(0), audio(1)];
    let (mut app, ids) = season(&[file(), file()]);
    edit_videos(&mut app, VideoEdit::CmVersion(true));
    let edited = dolby_vision_sets(&app, &ids);
    edit_videos(&mut app, VideoEdit::Encode(true));
    for set in dolby_vision_sets(&app, &ids) {
        assert_eq!(set.map(|set| set.target), Some(TO_81));
    }
    edit_videos(&mut app, VideoEdit::Encode(false));
    assert_eq!(dolby_vision_sets(&app, &ids), edited);

    // a goal that is taken back while the encode is on leaves the same
    edit_videos(&mut app, VideoEdit::Encode(true));
    for goal in [Some(DvGoal::of(TO_81)), None] {
        set_goal(&mut app, goal);
    }
    edit_videos(&mut app, VideoEdit::Encode(false));
    assert_eq!(dolby_vision_sets(&app, &ids), edited);
}

#[test]
fn the_cm_version_beside_a_goal_is_there_again_after_webm() {
    let file = || vec![dolby_vision_7(0), audio(1)];
    let container = |of| bulk::Message::EditFiles(bulk::FileEdit::Container(of));
    // whatever becomes of the encode in between
    for encodes in [&[][..], &[false], &[false, true]] {
        let (mut app, ids) = season(&[file(), file()]);
        edit_videos(&mut app, VideoEdit::Encode(true));
        set_goal(&mut app, Some(DvGoal::of(TO_81)));
        edit_videos(&mut app, VideoEdit::CmVersion(true));
        let edited = dolby_vision_sets(&app, &ids);
        assert!(edited.iter().flatten().all(|set| set.cm_version.is_some()));

        send(&mut app, container(Container::Webm));
        for on in encodes {
            edit_videos(&mut app, VideoEdit::Encode(*on));
        }
        send(&mut app, container(Container::Mkv));
        edit_videos(&mut app, VideoEdit::Encode(false));
        assert_eq!(dolby_vision_sets(&app, &ids), edited);
    }
}

#[test]
fn a_bake_is_for_the_tracks_with_a_fel() {
    let (mut app, ids) = season(&[vec![brighter_fel(0)], vec![hdr10(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::BakeFel(false));
    let fel = [0, 1].map(|at| encode(&app, ids[at], 0).unwrap().fel);
    assert_eq!(fel, [Some(FelUse::BaseLayer), None]);
}

fn with_hdr10plus() -> Track {
    let mut with = hdr10(0);
    if let Track::Video(video) = &mut with {
        video.hdr = HdrFormat::Hdr10Plus;
        video.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..BitstreamInfo::default()
        });
    }

    with
}

/// A track that HDR10+ can be measured of
fn measurable() -> Track {
    let mut measurable = hdr10(0);
    if let Track::Video(video) = &mut measurable {
        video.pix_fmt = Some("yuv420p10le".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        (video.width, video.height) = (3840, 2160);
    }

    measurable
}

#[test]
fn hdr10plus_is_dropped_where_it_is_and_measured_where_it_is_missing() {
    let (mut app, ids) = season(&[vec![with_hdr10plus()], vec![measurable()], vec![video(0)]]);
    let sets = |app: &App| {
        [0, 1, 2].map(|at| {
            let spec = &session(app, ids[at]).edits().spec;
            let video = spec
                .transform(TrackRef::input(0))
                .and_then(Intents::video)?;
            video.hdr10plus.clone()
        })
    };
    edit_videos(&mut app, VideoEdit::MeasureMissingHdr10Plus(true));
    assert_eq!(sets(&app), [None, Some(Hdr10Plus::Measured), None]);
    edit_videos(&mut app, VideoEdit::DropAllHdr10Plus(true));
    let both = [Some(Hdr10Plus::Drop), Some(Hdr10Plus::Measured), None];
    assert_eq!(sets(&app), both);

    edit_videos(&mut app, VideoEdit::MeasureMissingHdr10Plus(false));
    assert_eq!(sets(&app), [Some(Hdr10Plus::Drop), None, None]);
    edit_videos(&mut app, VideoEdit::DropAllHdr10Plus(false));
    assert_eq!(sets(&app), [None, None, None]);
    assert!(will_change(&app).is_empty());
}

#[test]
fn the_switch_of_hdr10plus_drops_or_measures_where_the_tracks_agree() {
    let [drop, measured] = [Some(Hdr10Plus::Drop), Some(Hdr10Plus::Measured)];
    let alike = |track: fn() -> Track| [vec![track()], vec![track()], vec![video(0)]];
    let differ = [vec![with_hdr10plus()], vec![measurable()], vec![video(0)]];
    for (files, set) in [
        (alike(with_hdr10plus), [drop.clone(), drop, None]),
        (alike(measurable), [measured.clone(), measured, None]),
        // each of these has a switch of its own
        (differ, [None, None, None]),
    ] {
        let (mut app, ids) = season(&files);
        let sets = |app: &App| {
            [0, 1, 2].map(|at| {
                let spec = &session(app, ids[at]).edits().spec;
                let video = spec.transform(TrackRef::input(0));
                video.and_then(Intents::video)?.hdr10plus.clone()
            })
        };
        edit_videos(&mut app, VideoEdit::Hdr10Plus(true));
        assert_eq!(sets(&app), set);
        edit_videos(&mut app, VideoEdit::Hdr10Plus(false));
        assert_eq!(sets(&app), [None, None, None]);
    }
}

#[test]
fn the_metadata_is_extracted_where_the_output_has_it() {
    let (mut app, ids) = season(&[
        vec![dolby_vision_7(0)],
        vec![hdr10(0)],
        vec![dolby_vision_7(0)],
    ]);
    let written = |app: &App| -> Vec<Vec<PathBuf>> {
        let paths = |file: &FileId| {
            let extracts = session(app, *file).edits().spec.extracts.iter();
            extracts.map(|extract| extract.path().to_owned()).collect()
        };
        ids.iter().map(paths).collect()
    };
    let press = |app: &mut App| {
        send(
            app,
            bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
        );
        in_pane(app, workbench::Message::ExtractRpu(TrackRef::input(0)));
    };

    // one has it already, and the press gives it to the other
    let alone_first = workbench::Message::ExtractRpu(TrackRef::input(0));
    alone(&mut app, ids[0], [alone_first]);
    press(&mut app);
    let paths = written(&app);
    assert_eq!(paths.iter().map(Vec::len).collect::<Vec<_>>(), [1, 0, 1]);
    assert_ne!(paths[0], paths[2]);
    assert_eq!(will_change(&app), [ids[0], ids[2]]);

    press(&mut app);
    assert!(will_change(&app).is_empty());
}

#[test]
fn hdr10plus_that_is_measured_is_extracted_too() {
    let (mut app, ids) = season(&[vec![with_hdr10plus()], vec![measurable()], vec![video(0)]]);
    let press = |app: &mut App| {
        send(
            app,
            bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
        );
        let any = TrackRef::input(0);
        in_pane(app, workbench::Message::ExtractHdr10Plus(any));
    };
    let extracts = |app: &App| {
        [0, 1, 2].map(|at| {
            let extracts = &session(app, ids[at]).edits().spec.extracts;
            extracts.iter().map(|of| of.subject()).collect::<Vec<_>>()
        })
    };
    let own = || vec![ExtractRef::Hdr10Plus(TrackRef::input(0))];

    press(&mut app);
    assert_eq!(extracts(&app), [own(), vec![], vec![]]);
    edit_videos(&mut app, VideoEdit::MeasureMissingHdr10Plus(true));
    press(&mut app);
    assert_eq!(extracts(&app), [own(), own(), vec![]]);
    assert_eq!(will_change(&app), ids[..2]);

    // without it there is nothing to extract, which holds the file back
    // rather than write nothing
    edit_videos(&mut app, VideoEdit::MeasureMissingHdr10Plus(false));
    assert_eq!(will_change(&app), ids[..1]);
    assert_eq!(session(&app, ids[1]).plan().errors.len(), 1);
    press(&mut app);
    assert!(will_change(&app).is_empty());
    assert!(session(&app, ids[1]).plan().errors.is_empty());
}

#[test]
fn the_page_of_every_parameter_edits_the_line_of_every_file() {
    use crate::parameter_editor::Message as InPage;

    let (mut app, ids) = season(&[vec![video(0)], vec![audio(0), video(1)], vec![video(0)]]);
    edit_videos(&mut app, VideoEdit::Encode(true));
    edit_videos(&mut app, VideoEdit::Expert(true, None));
    type_line(&mut app, "--crf 20");
    let of = [(0, 0), (1, 1), (2, 0)];
    let given = |app: &App, name: &str| {
        of.map(|(at, track)| match encode(app, ids[at], track)?.settings {
            EncoderSettings::Expert { parameters, .. } => {
                parameters.value_of(name).map(str::to_owned)
            }
            EncoderSettings::Simple { .. } => None,
        })
    };
    let all = |value: &str| [(); 3].map(|()| Some(value.to_owned()));
    let page = |app: &mut App, message| {
        let _ = app.update(Message::ParameterEditor(message));
    };
    let open = |app: &mut App| {
        in_pane(
            app,
            workbench::Message::OpenParameterEditor(TrackRef::input(0)),
        );
    };

    open(&mut app);
    assert!(app.page.is_some());
    page(&mut app, InPage::Add("aq-mode"));
    assert_eq!(given(&app, "aq-mode"), all("2"));
    for text in ["", "1", "19"] {
        page(&mut app, InPage::Typed("crf", text.to_owned()));
    }
    assert_eq!(given(&app, "crf"), all("19"));
    page(&mut app, InPage::Search("psy".to_owned()));

    // what was typed in one field goes at once, and the page follows
    send(&mut app, bulk::Message::Undo);
    assert_eq!(given(&app, "crf"), all("20"));
    assert_eq!(given(&app, "aq-mode"), all("2"));
    page(&mut app, InPage::TakeSet(set("--crf 18")));
    assert_eq!(given(&app, "crf"), all("18"));

    page(&mut app, InPage::Close);
    assert!(app.page.is_none() && app.bulk.has_pane());

    // files whose lines differ share no page
    let track = TrackRef::input(0);
    let pane = workbench::Message::Processing(Some(track.into()));
    let other = workbench::Message::TakeSet(track, set("--crf 30"));
    alone(&mut app, ids[2], [pane, other]);
    send(
        &mut app,
        bulk::Message::Processing(bulk::Scope::every(TrackKind::Video)),
    );
    open(&mut app);
    assert!(app.page.is_none());
}

#[test]
fn the_pane_of_a_row_edits_the_videos_of_that_row_alone() {
    use crate::parameter_editor::Message as InPage;

    let film = || vec![picture(0, 3840, 2160), picture(1, 640, 480)];
    let (mut app, ids) = season(&[film(), film()]);
    let small = bulk::Scope {
        kind: TrackKind::Video,
        row: Some(vec![(ids[0], TrackRef::input(1))]),
    };
    send(&mut app, bulk::Message::Processing(small.clone()));
    let any = TrackRef::input(0);
    for edit in [VideoEdit::Encode(true), VideoEdit::Expert(true, None)] {
        in_pane(&mut app, workbench::Message::VideoEdit(any, edit));
    }
    type_line(&mut app, "--crf 20");
    let crf = |app: &App| {
        [(0, 0), (0, 1), (1, 0), (1, 1)].map(|(at, track)| {
            match encode(app, ids[at], track)?.settings {
                EncoderSettings::Expert { parameters, .. } => {
                    parameters.value_of("crf").map(str::to_owned)
                }
                EncoderSettings::Simple { .. } => None,
            }
        })
    };
    let of_row = |value: &str| {
        let value = Some(value.to_owned());

        [None, value.clone(), None, value]
    };
    assert_eq!(crf(&app), of_row("20"));

    // the page of every parameter is of the same tracks, and goes back
    in_pane(&mut app, workbench::Message::OpenParameterEditor(any));
    assert!(app.page.is_some());
    for message in [InPage::Typed("crf", "19".to_owned()), InPage::Close] {
        let _ = app.update(Message::ParameterEditor(message));
    }
    assert_eq!(crf(&app), of_row("19"));
    assert_eq!(app.bulk.in_pane(), Some(&small));
}

#[test]
fn the_page_of_the_shared_line_closes_with_what_it_is_of() {
    let videos = || vec![video(0)];
    let opened = || {
        let (mut app, ids) = season(&[videos(), videos(), videos()]);
        edit_videos(&mut app, VideoEdit::Encode(true));
        edit_videos(&mut app, VideoEdit::Expert(true, None));
        type_line(&mut app, "--crf 20");
        let open = workbench::Message::OpenParameterEditor(TrackRef::input(0));
        in_pane(&mut app, open);
        assert!(app.page.is_some());

        (app, ids)
    };

    // another file leaves, then the file whose line the page shows
    let (mut app, ids) = opened();
    let _ = app.update(Message::Remove(ids[2]));
    assert!(app.page.is_some());
    let _ = app.update(Message::Remove(ids[0]));
    assert!(app.page.is_none());

    // the encodes are taken back until they have no line
    let (mut app, _) = opened();
    send(&mut app, bulk::Message::Undo);
    send(&mut app, bulk::Message::Undo);
    assert!(app.page.is_none());
}

/// The Dolby Vision set of the video track of `file`
fn dolby_vision(app: &App, file: FileId) -> Option<DolbyVision> {
    let transform = (session(app, file).edits().spec).transform(TrackRef::input(0));

    transform.and_then(Intents::video)?.dolby_vision.clone()
}

#[test]
fn a_number_that_does_not_fit_leaves_the_goal_and_the_other_edits() {
    let one = || vec![dolby_vision_7(0)];
    let (mut app, ids) = season(&[one(), one()]);
    set_goal(&mut app, Some(DvGoal::of(TO_81)));
    edit_videos(&mut app, VideoEdit::Level6(true));
    edit_videos(&mut app, VideoEdit::Luminance(Luminance::Max, 1000));
    edit_videos(&mut app, VideoEdit::Area(ActiveAreaPick::Offsets));
    edit_videos(&mut app, VideoEdit::Offset(Side::Top, 280));
    let fits = dolby_vision(&app, ids[0]);
    assert!(fits.as_ref().is_some_and(|set| set.level6.is_some()));

    // the plan refuses the number, and nothing is written without the goal
    edit_videos(&mut app, VideoEdit::Offset(Side::Top, 2800));
    assert_eq!(target(&app, ids[0]), Some(TO_81));
    assert!(!session(&app, ids[0]).plan().errors.is_empty());
    assert!(will_change(&app).is_empty());

    edit_videos(&mut app, VideoEdit::Offset(Side::Top, 280));
    assert_eq!(dolby_vision(&app, ids[0]), fits);
    assert_eq!(will_change(&app), ids);
}

#[test]
fn a_peak_that_is_cleared_to_type_another_leaves_the_goal() {
    let one = || {
        let mut track = hdr10(0);
        if let Track::Video(video) = &mut track {
            video.hdr = HdrFormat::Hdr10Plus;
            video.hdr10 = Some(Hdr10Info {
                max_cll: Some(1000),
                max_fall: Some(400),
                min_luminance: Some(0.005),
                max_luminance: Some(1000.0),
                mastering_primaries: None,
            });
            video.bitstream = Some(BitstreamInfo {
                hdr10plus: true,
                hdr10plus_version: Some(1),
                ..video.bitstream.clone().unwrap_or_default()
            });
        }
        vec![track]
    };
    let (mut app, ids) = season(&[one(), one()]);
    let goal = DvGoal {
        from_hdr10plus: Some(PeakSource::Histogram),
        ..DvGoal::of(TO_81)
    };
    set_goal(&mut app, Some(goal));
    edit_videos(&mut app, VideoEdit::Level6(true));
    // where the RPUs come from, and a value that is not typed over
    let left = |app: &App| {
        let set = dolby_vision(app, ids[0])?;
        Some((set.source, set.level6?.max_frame_average_light_level))
    };
    let before = left(&app);
    assert!(matches!(before, Some((RpuSource::Hdr10Plus { .. }, 400))));

    for typed in [100, 0, 4000] {
        edit_videos(&mut app, VideoEdit::Luminance(Luminance::Max, typed));
        assert_eq!(left(&app), before, "{typed}");
    }
}

#[test]
fn undo_switches_a_section_off_that_the_press_switched_on() {
    let (mut app, _) = season(&[vec![dolby_vision_7(0)], vec![dolby_vision_7(0)]]);
    edit_videos(&mut app, VideoEdit::DolbyVision(true));
    assert!(app.bulk.has_open_section());
    send(&mut app, bulk::Message::Undo);
    assert!(!app.bulk.has_open_section());
}

#[test]
fn a_pick_of_the_gpu_that_is_in_use_keeps_the_quality_of_each_file() {
    let (mut app, ids) = season(&[vec![video(0)], vec![video(0)]]);
    let nvenc = EncodeOnPick {
        encoder: VideoEncoder::Nvenc,
        gpu: Some("GPU".to_owned()),
        codecs: vec![(VideoCodec::Hevc, 24), (VideoCodec::Av1, 30)],
    };
    let any = TrackRef::input(0);
    let pick = |before| workbench::Message::PickEncodeOn(any, nvenc.clone(), before);
    edit_videos(&mut app, VideoEdit::Encode(true));
    in_pane(&mut app, pick(None));
    // each file has a codec and a quality of its own
    for (id, codec, quality) in [
        (ids[0], VideoCodec::Hevc, 19),
        (ids[1], VideoCodec::Av1, 40),
    ] {
        let edits = [VideoEdit::Codec(codec, None), VideoEdit::Quality(quality)];
        let edits = edits.map(|edit| workbench::Message::VideoEdit(any, edit));
        alone(&mut app, id, edits);
    }
    let before = specs(&app, &ids);

    in_pane(&mut app, pick(Some(nvenc.clone())));
    assert_eq!(specs(&app, &ids), before);
}
