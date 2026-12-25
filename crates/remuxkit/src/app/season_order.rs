//! Tests of edits that wait for whether the order of a season's tracks holds

use remuxkit_core::probe::{Track, TrackKind};
use remuxkit_core::spec::{AudioCodec, Edit, TrackFlag, TrackRef};
use remuxkit_core::testing::{subtitle, video};

use super::seasons::{press, row_of, season, send, session, sound};
use super::{App, Message};
use crate::bulk::{self, OrderAnswer, RowEdit};
use crate::files::FileId;
use crate::workbench::{self, AudioEdit};

/// Opens the pane on the row that has `track` of `file`, an audio track
fn open_audio(app: &mut App, file: FileId, track: TrackRef) {
    let scope = bulk::Scope {
        kind: TrackKind::Audio,
        row: Some(vec![(file, track)]),
    };
    send(app, bulk::Message::Processing(scope));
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
    let of_size = |id: u32| {
        let mut track = sound(id, "truehd", "en");
        if let Track::Audio(audio) = &mut track {
            audio.common.size_bytes = Some(1000 * u64::from(id));
        }
        track
    };
    let one = || vec![video(0), of_size(1), of_size(2)];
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
