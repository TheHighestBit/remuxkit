//! Tests of edits that wait for whether the order of a season's tracks holds

use remuxkit_core::probe::{Track, TrackKind};
use remuxkit_core::spec::{AudioCodec, Edit, Intents, TrackFlag, TrackRef};
use remuxkit_core::testing::{subtitle, video};

use super::seasons::{press, row_of, season, send, session, sound};
use super::{App, Message};
use crate::bulk::{self, OrderAnswer, RowEdit};
use crate::files::FileId;
use crate::workbench::{self, AudioEdit, VideoEdit};

/// Opens the pane on the row that has `track` of `file`
fn open_pane(app: &mut App, file: FileId, track: TrackRef, kind: TrackKind) {
    let row = Some(vec![(file, track)]);
    send(app, bulk::Message::Processing(bulk::Scope { kind, row }));
}

fn open_audio(app: &mut App, file: FileId, track: TrackRef) {
    open_pane(app, file, track, TrackKind::Audio);
}

/// A TrueHD track of this size
fn truehd(id: u32, bytes: u64) -> Track {
    let mut track = sound(id, "truehd", "en");
    if let Track::Audio(audio) = &mut track {
        audio.common.size_bytes = Some(bytes);
    }

    track
}

fn edit_audio(app: &mut App, track: TrackRef, edit: AudioEdit) {
    let edit = workbench::Message::AudioEdit(track, edit);
    send(app, bulk::Message::Pane(edit));
}

#[test]
fn an_edit_that_waits_is_given_up_by_an_edit_of_every_track() {
    let exclude = RowEdit::Keep(false);
    for other in [
        bulk::Message::ResetAll,
        bulk::Message::Undo,
        bulk::Message::EditAll(TrackKind::Subtitle, exclude),
    ] {
        let one = || vec![video(0), subtitle(1), subtitle(2)];
        let (mut app, ids) = season(&[one(), one()]);
        press(&mut app, ids[0], 1, RowEdit::Flag(TrackFlag::Forced, true));
        assert!(app.bulk.waits());

        let said = format!("{other:?}");
        send(&mut app, other);
        assert!(!app.bulk.waits(), "{said}");
    }
}

#[test]
fn a_name_that_waits_is_not_lost_to_a_press_in_the_pane() {
    let one = || vec![video(0), subtitle(1), subtitle(2), sound(3, "ac3", "en")];
    let (mut app, ids) = season(&[one(), one()]);
    let audio = TrackRef::input(3);
    open_audio(&mut app, ids[0], audio);
    let row = row_of(&app, ids[0], TrackRef::input(2));
    send(&mut app, bulk::Message::EditName(row.clone()));
    send(&mut app, bulk::Message::NameTyped(row, "SDH".to_owned()));
    edit_audio(&mut app, audio, AudioEdit::Encode(true));
    assert!(app.bulk.name_waits());

    send(&mut app, bulk::Message::Order(OrderAnswer::All));
    for id in ids {
        let tracks = &session(&app, id).edits().spec.tracks;
        let named = tracks.iter().find(|track| track.id == 2).unwrap();
        assert_eq!(named.name, Edit::Set("SDH".to_owned()));
    }
}

#[test]
fn the_order_is_asked_about_once_for_the_copies_of_a_track() {
    let one = || vec![video(0), truehd(1, 1000), truehd(2, 2000)];
    let (mut app, ids) = season(&[one(), one(), one()]);
    let source = TrackRef::input(1);
    open_audio(&mut app, ids[0], source);
    let copy = workbench::Message::AddDerived(source);
    send(&mut app, bulk::Message::Pane(copy));
    assert!(app.bulk.waits());
    send(&mut app, bulk::Message::Order(OrderAnswer::All));

    let copy = source.nth_derived(1);
    for edit in [
        AudioEdit::Codec(AudioCodec::Opus),
        AudioEdit::Bitrate(256),
        AudioEdit::Codec(AudioCodec::Ac3),
    ] {
        open_audio(&mut app, ids[0], copy);
        edit_audio(&mut app, copy, edit);
        assert!(!app.bulk.waits(), "{edit:?}");
    }
}

#[test]
fn the_pane_closes_once_its_files_are_queued() {
    let one = || vec![video(0), sound(1, "ac3", "en"), sound(2, "dts", "en")];
    let (mut app, ids) = season(&[one(), one()]);
    press(&mut app, ids[0], 2, RowEdit::Keep(false));
    open_audio(&mut app, ids[0], TrackRef::input(1));
    let _ = app.update(Message::Bulk(bulk::Message::Apply));
    assert_eq!(app.queue.len(), 2);
    assert!(!app.bulk.has_pane());
}

#[test]
fn a_file_that_is_skipped_is_not_asked_about_again_for_its_copies() {
    let one = |sizes: [u64; 2]| vec![video(0), truehd(1, sizes[0]), truehd(2, sizes[1])];
    let usual = || one([1000, 2000]);
    let (mut app, ids) = season(&[usual(), usual(), usual(), one([2000, 1000])]);
    // each file got its copies alone
    for id in &ids {
        let _ = app.update(Message::Select(*id));
        for track in [1, 2] {
            let add = workbench::Message::AddDerived(TrackRef::input(track));
            let _ = app.update(Message::Workbench(add));
        }
    }
    let _ = app.update(Message::BackToSelection);

    let copy = TrackRef::input(1).nth_derived(1);
    open_audio(&mut app, ids[0], copy);
    edit_audio(&mut app, copy, AudioEdit::Codec(AudioCodec::Opus));
    assert!(app.bulk.waits());
    send(&mut app, bulk::Message::Order(OrderAnswer::Skip));
    assert!(!app.bulk.waits());
    let is_opus = |id: &FileId| {
        let intents = session(&app, *id).edits().spec.transform(copy);
        let encode = intents.and_then(Intents::audio_encode);
        encode.is_some_and(|encode| encode.codec == AudioCodec::Opus)
    };
    let opus: Vec<bool> = ids.iter().map(is_opus).collect();
    assert_eq!(opus, [true, true, true, false]);
}

#[test]
fn a_copy_that_is_ignored_keeps_its_bitrate_when_one_is_added_again() {
    let one = || vec![video(0), truehd(1, 1000)];
    let (mut app, ids) = season(&[one(), one()]);
    let source = TrackRef::input(1);
    let copy = source.nth_derived(1);
    let add = || bulk::Message::Pane(workbench::Message::AddDerived(source));
    let bitrate = |app: &App, id: FileId| {
        let intents = session(app, id).edits().spec.transform(copy);
        intents
            .and_then(Intents::audio_encode)
            .unwrap()
            .bitrate_kbps
    };
    open_audio(&mut app, ids[0], source);
    send(&mut app, add());
    let new = bitrate(&app, ids[0]);
    open_audio(&mut app, ids[0], copy);
    edit_audio(&mut app, copy, AudioEdit::Bitrate(448));
    assert_ne!(new, Some(448));
    send(&mut app, bulk::Message::Ignore(vec![(ids[0], copy)], true));

    open_audio(&mut app, ids[0], source);
    send(&mut app, add());
    assert_eq!(bitrate(&app, ids[0]), Some(448));
    assert_eq!(bitrate(&app, ids[1]), new);
}

#[test]
fn the_page_of_every_parameter_opens_once_the_order_holds() {
    let one = || vec![video(0), video(1)];
    let (mut app, ids) = season(&[one(), one()]);
    let first = TrackRef::input(0);
    let edit = |edit| bulk::Message::Pane(workbench::Message::VideoEdit(first, edit));
    let every = bulk::Scope::every(TrackKind::Video);
    send(&mut app, bulk::Message::Processing(every));
    send(&mut app, edit(VideoEdit::Encode(true)));
    send(&mut app, edit(VideoEdit::Expert(true, None)));
    assert!(!app.bulk.waits(), "it is of every video");

    open_pane(&mut app, ids[0], first, TrackKind::Video);
    let page = workbench::Message::OpenParameterEditor(first);
    send(&mut app, bulk::Message::Pane(page));
    assert!(app.bulk.waits() && app.page.is_none());
    send(&mut app, bulk::Message::Order(OrderAnswer::All));
    assert!(app.page.is_some());
}

#[test]
fn undo_is_offered_while_an_edit_waits() {
    let one = || vec![video(0), subtitle(1), subtitle(2)];
    let (mut app, ids) = season(&[one(), one()]);
    assert!(!app.bulk.can_undo(&app.files));
    press(&mut app, ids[0], 1, RowEdit::Flag(TrackFlag::Forced, true));
    assert!(app.bulk.can_undo(&app.files));
}
