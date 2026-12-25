//! Tests of the keys of the table of a season

use iced::keyboard::key::Named;
use iced::keyboard::{Key, Modifiers};
use iced::widget::Id;
use remuxkit_core::probe::{Track, TrackKind};
use remuxkit_core::spec::{AudioCodec, Intents, TrackFlag, TrackRef};
use remuxkit_core::testing::{subtitle, video};
use remuxkit_core::tools::Tools;

use super::season_files::{
    attachments, chapters, coded, extractions, titles, with_attachments, with_chapters,
};
use super::seasons::{kept, press, row_of, season, send, session, sound, will_change};
use super::test_window::Window;
use super::{App, Message, Shown};
use crate::bulk::{self, OrderAnswer, RowEdit};
use crate::files::{FileId, JobState};
use crate::focus::{Area, Focus, Seen, TABLE};
use crate::workbench::{AudioEdit, shown_track};

/// Three files with a video, two sounds and a subtitle track
fn episodes() -> (Window, Vec<FileId>) {
    let tracks = || -> Vec<Track> {
        vec![
            video(0),
            sound(1, "truehd", "en"),
            sound(2, "ac3", "de"),
            subtitle(3),
        ]
    };
    let (app, ids) = season(&[tracks(), tracks(), tracks()]);

    (Window::new(app), ids)
}

/// The lines of `episodes`: VIDEO and its row, AUDIO and its two, SUBTITLES
/// and its row, and ATTACHMENTS. No file has chapters
const LINES: usize = 8;

#[test]
fn the_cursor_goes_over_every_heading_and_row_and_stops_at_the_ends() {
    let (mut window, _) = episodes();
    let first = window.cursor();
    window.press(Named::ArrowDown);
    assert_eq!(window.app.focus.seen, Seen::Shown);
    assert_eq!(window.cursor(), first, "the first key only shows it");

    let mut tops = vec![first];
    for _ in 1..LINES {
        window.press(Named::ArrowDown);
        tops.push(window.cursor());
    }
    assert!(tops.is_sorted_by(|above, below| above < below), "{tops:?}");
    window.press(Named::ArrowDown);
    assert_eq!(window.cursor(), tops[LINES - 1]);

    window.press(Named::ArrowUp);
    assert_eq!(window.cursor(), tops[LINES - 2]);
    window.press(Named::Home);
    assert_eq!(window.cursor(), first);
    window.press(Named::End);
    assert_eq!(window.cursor(), tops[LINES - 1]);
    window.press(Named::PageUp);
    assert_eq!(window.cursor(), first, "ten lines are more than there are");
}

#[test]
fn tab_goes_to_the_files_of_the_row_under_the_cursor_alone() {
    let (mut window, ids) = episodes();
    // the first key only shows the cursor, which is on VIDEO
    window.press(Named::ArrowDown);
    window.press(Named::ArrowDown);
    assert_eq!(window.tabs(), [], "the keys press the controls of a row");

    // a press of the pointer takes the cursor to the row that it opens
    window.app.focus = Focus::table(Seen::Hidden);
    let row = (ids[0], TrackRef::input(1));
    send(&mut window.app, bulk::Message::Unfold(row, true));
    let all = window.stops().stops;
    let on_row = window.tabs();
    assert_eq!(on_row.len(), 2 * ids.len(), "{on_row:?}");
    let first = on_row[0].clone();

    window.app.focus = Focus::table(Seen::Shown);
    window.press(Named::Home);
    assert_eq!(window.tabs(), [], "nor has the heading of VIDEO any");

    // a press goes to any other control too
    let other = all.iter().find(|stop| stop.id == first).unwrap();
    let _ = window.app.on_press();
    let _ = window.app.on_placed(Some(other.clone()));
    assert_eq!(window.app.focus.at, first);
    window.press(Named::Tab);
    assert_ne!(window.app.focus.area, Area::Workbench);
}

#[test]
fn a_name_stays_open_when_its_press_is_over_before_it_is_placed() {
    let (mut window, ids) = episodes();
    let on = window.stops().stops[0].clone();
    let row = row_of(&window.app, ids[0], TrackRef::input(2));
    let field = bulk::name_field(&row);
    for late in [Some(on), None] {
        let _ = window.app.on_press();
        send(&mut window.app, bulk::Message::EditName(row.clone()));
        let _ = window.app.on_placed(late.clone());
        assert!(window.app.bulk.types_in(&field));
        assert_eq!(window.app.focus.at, field);

        // the next press ends it
        let _ = window.app.on_press();
        let _ = window.app.on_placed(late);
        assert!(!window.app.bulk.types_in(&field));
    }
}

#[test]
fn the_keys_carry_on_from_a_row_that_was_pressed() {
    let (mut window, ids) = episodes();
    window.press(Named::End);
    window.press(Named::End);
    let last = window.cursor();

    let _ = window.app.on_press();
    let edit = RowEdit::Keep(false);
    press(&mut window.app, ids[0], 2, edit);
    let pressed = window.cursor();
    assert!(pressed < last);
    assert_eq!(window.app.focus.seen, Seen::Placed);
    window.press(Named::ArrowDown);
    assert!(window.cursor() > pressed, "at once");
}

/// The window of `app` with the cursor `down` lines under the first
fn at_line(app: App, down: usize) -> Window {
    let mut window = Window::new(app);
    window.app.focus = Focus::table(Seen::Shown);
    window.press(Named::Home);
    let walk = window.stops();
    for _ in 0..down {
        let key = Key::Named(Named::ArrowDown);
        let press = Message::KeyAmongStops(key, Modifiers::empty(), walk.clone());
        let _ = window.app.update(press);
    }

    window
}

fn letter(window: &mut Window, key: &str) {
    window.key(Key::Character(key.into()), Modifiers::empty());
}

fn type_text(window: &mut Window, text: &str) {
    for typed in text.chars() {
        match typed {
            ' ' => window.press(Named::Space),
            _ => letter(window, &typed.to_string()),
        }
    }
}

/// Presses the shortcut that takes the last edit back
fn undo(window: &mut Window) {
    window.key(Key::Character("z".into()), Modifiers::COMMAND);
}

/// Has a job of `file` wait in the queue
fn hold(app: &mut App, file: FileId) {
    app.files.get_mut(file).unwrap().job = Some(JobState::Queued(Tools::default()));
}

/// Four episodes: the AC-3 is excluded in the second, edits pass that of the
/// third by, and a job holds the last. The cursor is on the row of the AC-3
fn that_differ() -> (Window, Vec<FileId>) {
    let tracks = || {
        vec![
            video(0),
            coded(sound(1, "truehd", "en"), "A_TRUEHD"),
            coded(sound(2, "ac3", "en"), "A_AC3"),
            subtitle(3),
        ]
    };
    let (mut app, ids) = season(&[tracks(), tracks(), tracks(), tracks()]);
    let _ = app.update(Message::Select(ids[1]));
    let toggle = crate::workbench::Message::Toggle(AC3);
    let _ = app.update(Message::Workbench(toggle));
    let _ = app.update(Message::BackToSelection);
    send(&mut app, bulk::Message::Ignore(vec![(ids[2], AC3)], true));
    hold(&mut app, ids[3]);

    (at_line(app, 4), ids)
}

const AC3: TrackRef = TrackRef::input(2);

/// Which of `ids` keep the AC-3
fn keep_ac3(window: &Window, ids: &[FileId]) -> Vec<bool> {
    let keeps = |id: &FileId| kept(&window.app, *id).contains(&2);

    ids.iter().map(keeps).collect()
}

#[test]
fn space_keeps_the_tracks_of_the_row_and_then_excludes_them() {
    let (mut window, ids) = that_differ();
    assert_eq!(keep_ac3(&window, &ids), [true, false, true, true]);

    window.press(Named::Space);
    assert_eq!(keep_ac3(&window, &ids), [true; 4], "only some were kept");
    window.press(Named::Space);
    assert_eq!(keep_ac3(&window, &ids), [false, false, true, true]);
    undo(&mut window);
    assert_eq!(keep_ac3(&window, &ids), [true; 4]);
    undo(&mut window);
    assert_eq!(keep_ac3(&window, &ids), [true, false, true, true]);
}

#[test]
fn a_letter_sets_its_flag_on_the_tracks_of_the_row() {
    let flags = [
        ("d", TrackFlag::Default),
        ("f", TrackFlag::Forced),
        ("s", TrackFlag::HearingImpaired),
        ("v", TrackFlag::VisualImpaired),
        ("c", TrackFlag::Commentary),
        ("o", TrackFlag::Original),
        ("t", TrackFlag::TextDescriptions),
    ];
    for (key, flag) in flags {
        let (mut window, ids) = that_differ();
        let set = |window: &Window| -> Vec<bool> {
            let of = |id: &FileId| {
                let shown = shown_track(AC3, session(&window.app, *id)).unwrap();
                shown.flags.iter().any(|(of, set)| *of == flag && *set)
            };
            ids.iter().map(of).collect()
        };
        // an excluded track takes no default
        window.press(Named::Space);
        let before = set(&window);
        letter(&mut window, key);
        let on = !(before[0] && before[1]);
        assert_eq!(set(&window), [on, on, before[2], before[3]], "{flag}");
        letter(&mut window, key);
        assert_eq!(set(&window), [!on, !on, before[2], before[3]], "{flag}");
        undo(&mut window);
        undo(&mut window);
        assert_eq!(set(&window), before, "{flag}");
    }
}

#[test]
fn e_extracts_the_tracks_of_the_row_and_then_no_longer() {
    let (mut window, ids) = that_differ();
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [1, 1, 0, 0]);
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [0; 4]);
    undo(&mut window);
    assert_eq!(extractions(&window.app, &ids), [1, 1, 0, 0]);
}

#[test]
fn a_heading_keeps_excludes_and_extracts_every_track_of_its_kind() {
    let (window, ids) = that_differ();
    let mut window = at_line(window.app, 2);
    window.press(Named::Space);
    assert_eq!(keep_ac3(&window, &ids), [true; 4], "one was excluded");
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [2, 2, 1, 0], "not ignored");
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [0; 4]);

    // under SUBTITLES none is asked about
    let mut window = at_line(window.app, 5);
    window.press(Named::Space);
    for id in &ids[..3] {
        assert!(!kept(&window.app, *id).contains(&3));
    }
    window.press(Named::Space);
    assert!(ids.iter().all(|id| kept(&window.app, *id).contains(&3)));

    // VIDEO does the same, but a job holds the last file
    let mut window = at_line(window.app, 0);
    for keeps in [false, true] {
        window.press(Named::Space);
        let has_video = |id: &FileId| kept(&window.app, *id).contains(&0);
        assert_eq!(
            ids.iter().map(has_video).collect::<Vec<_>>(),
            [keeps, keeps, keeps, true]
        );
    }
}

#[test]
fn enter_opens_the_pane_of_a_row_and_on_a_heading_that_of_its_rows() {
    let [video, audio, subtitles] = [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle];
    // the pane of the one row of video does what one of the heading would
    for (line, kind, is_of_row) in [
        (0, None, false),
        (1, Some(video), true),
        (2, Some(audio), false),
        (4, Some(audio), true),
        (6, Some(subtitles), true),
    ] {
        let (window, ids) = that_differ();
        let mut window = at_line(window.app, line);
        window.press(Named::Enter);
        let scope = window.app.bulk.in_pane();
        assert_eq!(scope.map(|scope| scope.kind), kind);
        let row = window.app.bulk.row_in_pane(&window.app.files);
        assert_eq!(row.map(|row| row.kind()), kind.filter(|_| is_of_row));
        // the pane of every audio track has no encode
        if !is_of_row {
            continue;
        }

        let encode = |on| crate::workbench::Message::AudioEdit(AC3, AudioEdit::Encode(on));
        send(&mut window.app, bulk::Message::Pane(encode(true)));
        let encoded = |id: &FileId| {
            let spec = &session(&window.app, *id).edits().spec;
            (spec.transform(AC3).and_then(Intents::audio_encode)).is_some()
        };
        let of_ac3 = line == 4;
        let encoded: Vec<bool> = ids.iter().map(encoded).collect();
        assert_eq!(encoded, [of_ac3, of_ac3, false, false]);
    }
}

/// Presses Enter on the row of the AC-3, which takes the focus into its pane
fn enter_pane(window: &mut Window) {
    window.press(Named::Enter);
    let walk = window.stops();
    let _ = window.app.update(Message::EnterProcessing(walk));
    assert!(window.app.bulk.has_pane());
    assert_eq!(window.app.focus.area, Area::Right);
    assert_ne!(window.app.focus.at, crate::workbench::BACK);
}

#[test]
fn the_focus_goes_back_to_the_row_as_its_pane_closes() {
    let (mut window, ids) = that_differ();
    let at = window.cursor();
    enter_pane(&mut window);
    window.press(Named::Escape);
    assert!(!window.app.bulk.has_pane());
    assert_eq!(window.app.focus, Focus::table(Seen::Shown));

    enter_pane(&mut window);
    window.key(Key::Named(Named::Tab), Modifiers::SHIFT);
    assert_eq!(window.app.focus.at, crate::workbench::BACK);
    window.press(Named::Space);
    assert!(!window.app.bulk.has_pane());
    assert_eq!(window.app.focus, Focus::table(Seen::Shown));
    assert_eq!(window.cursor(), at);

    // a control of the pane that leaves it open keeps the focus
    enter_pane(&mut window);
    let first = window.app.focus.clone();
    window.press(Named::Space);
    assert_eq!(window.app.focus, first);
    assert!(will_change(&window.app).contains(&ids[0]));
}

#[test]
fn a_pane_closes_once_nothing_is_left_that_it_edits() {
    for take_away in [
        bulk::Message::EditAll(TrackKind::Video, RowEdit::Keep(false)),
        bulk::Message::Apply,
    ] {
        let (mut window, ids) = that_differ();
        press(&mut window.app, ids[0], 0, RowEdit::Name("Film".to_owned()));
        let every = bulk::Scope::every(TrackKind::Video);
        send(&mut window.app, bulk::Message::Processing(every));
        let walk = window.stops();
        let _ = window.app.update(Message::EnterProcessing(walk));
        assert_eq!(window.app.focus.area, Area::Right);

        send(&mut window.app, take_away);
        assert!(!window.app.bulk.has_pane());
        assert!(window.app.focus.on_table());
    }
}

#[test]
fn the_table_takes_the_keys_when_the_view_changes() {
    let (mut window, ids) = episodes();
    let elsewhere = |at: &'static str, area| Focus {
        at: Id::new(at),
        area,
        place: 0,
        ..Focus::table(Seen::Placed)
    };
    window.app.focus = elsewhere("the name of a file", Area::Right);
    send(&mut window.app, bulk::Message::Open(ids[1]));
    assert_eq!(window.app.shown, Shown::File(ids[1]));
    assert_eq!(window.app.focus, Focus::table(Seen::Placed));

    window.app.focus = elsewhere("back to the files", Area::Workbench);
    let _ = window.app.update(Message::BackToSelection);
    assert_eq!(window.app.focus, Focus::table(Seen::Placed));

    // the list of files goes on where it was pressed
    window.app.focus = elsewhere("focus.rail", Area::Rail);
    let _ = window.app.update(Message::Select(ids[0]));
    assert_eq!(window.app.focus.area, Area::Rail);
}

#[test]
fn the_arrows_to_the_sides_open_and_close_the_row() {
    let (mut window, ids) = episodes();
    let file = bulk::file_stop(ids[0], AC3);
    let is_open = |window: &mut Window| {
        let stops = window.stops().stops;
        stops.iter().any(|stop| stop.id == file)
    };
    window.press(Named::ArrowRight);
    for _ in 0..4 {
        window.press(Named::ArrowRight);
        assert!(!is_open(&mut window));
        window.press(Named::ArrowDown);
    }
    window.press(Named::ArrowLeft);
    assert!(!is_open(&mut window));
    window.press(Named::ArrowRight);
    assert!(is_open(&mut window));
    window.press(Named::ArrowRight);
    assert!(is_open(&mut window));
    window.press(Named::ArrowLeft);
    assert!(!is_open(&mut window));
}

/// Two files whose TrueHD has a FLAC and an AC-3 copy, on lines 4 and 5
fn with_copies() -> (App, Vec<FileId>) {
    let tracks = || vec![video(0), sound(1, "truehd", "en"), sound(2, "ac3", "de")];
    let (mut app, ids) = season(&[tracks(), tracks()]);
    for codec in [AudioCodec::Flac, AudioCodec::Ac3] {
        let copy = RowEdit::Copy(vec![AudioEdit::Codec(codec)]);
        press(&mut app, ids[0], 1, copy);
    }

    (app, ids)
}

/// What the copies of the TrueHD of `file` are encoded to
fn copies(app: &App, file: FileId) -> Vec<AudioCodec> {
    let spec = &session(app, file).edits().spec;
    let derived = spec.tracks.iter().map(|track| track.track_ref());
    let derived = derived.filter(|track| track.is_derived());

    derived
        .map(|track| spec.transform(track).and_then(Intents::audio_encode))
        .map(|encode| encode.unwrap().codec)
        .collect()
}

#[test]
fn delete_removes_a_copy_and_leaves_the_cursor_on_the_next_row() {
    let (app, ids) = with_copies();
    assert_eq!(copies(&app, ids[1]), [AudioCodec::Flac, AudioCodec::Ac3]);
    let mut window = at_line(app, 4);
    let at = window.cursor();
    window.press(Named::Space);
    assert_eq!(
        copies(&window.app, ids[1]).len(),
        2,
        "it has no other state"
    );

    window.press(Named::Delete);
    assert_eq!(copies(&window.app, ids[0]), [AudioCodec::Ac3]);
    assert_eq!(copies(&window.app, ids[1]), [AudioCodec::Ac3]);
    assert_eq!(window.cursor(), at);
    window.press(Named::Delete);
    assert_eq!(copies(&window.app, ids[1]), []);

    // it is on the AC-3 of the files now, which stays
    window.press(Named::Delete);
    assert_eq!(kept(&window.app, ids[1]), [0, 1, 2]);
    window.press(Named::Space);
    assert_eq!(kept(&window.app, ids[1]), [0, 1]);
}

#[test]
fn the_cursor_stays_on_a_copy_whose_encode_changes() {
    let (app, ids) = with_copies();
    let mut window = at_line(app, 4);
    window.press(Named::Enter);
    let set = |edit| {
        let track = TrackRef::input(1).nth_derived(1);
        bulk::Message::Pane(crate::workbench::Message::AudioEdit(track, edit))
    };
    send(&mut window.app, set(AudioEdit::Codec(AudioCodec::Opus)));
    assert_eq!(
        copies(&window.app, ids[1]),
        [AudioCodec::Opus, AudioCodec::Ac3]
    );

    window.press(Named::Escape);
    window.press(Named::Delete);
    assert_eq!(copies(&window.app, ids[1]), [AudioCodec::Ac3]);
}

#[test]
fn a_key_whose_edit_goes_by_the_order_of_the_tracks_asks_first() {
    let tracks = || vec![video(0), subtitle(1), subtitle(2)];
    let (app, ids) = season(&[tracks(), tracks()]);
    let mut window = at_line(app, 3);
    window.press(Named::Space);
    assert!(window.app.bulk.waits());
    assert_eq!(kept(&window.app, ids[1]), [0, 1, 2]);

    // the question stands under the other row, and Tab reaches it
    let cancel = bulk::answer_stop(OrderAnswer::Cancel);
    let all = bulk::answer_stop(OrderAnswer::All);
    assert_eq!(window.tabs(), [all.clone(), cancel]);
    window.app.focus = Focus::table(Seen::Shown);
    window.press(Named::Tab);
    assert_eq!(window.app.focus.at, all);
    window.press(Named::Enter);
    assert_eq!(kept(&window.app, ids[1]), [0, 2]);

    // the keys go on from the row, which a second press keeps again
    assert_eq!(window.app.focus.at, TABLE);
    window.press(Named::Space);
    assert_eq!(kept(&window.app, ids[1]), [0, 1, 2]);
}

#[test]
fn the_chapters_heading_takes_the_keys_of_its_buttons() {
    // VIDEO, its row, AUDIO and its row are above it
    let of = || {
        let (app, ids) = with_chapters();
        (at_line(app, 4), ids)
    };
    let (mut window, ids) = of();
    let before = chapters(&window.app, &ids);
    letter(&mut window, "m");
    let numbered = "Chapter 01|Chapter 02";
    assert_eq!(chapters(&window.app, &ids)[..2], [numbered, numbered]);
    undo(&mut window);
    assert_eq!(chapters(&window.app, &ids), before);

    letter(&mut window, "x");
    assert_eq!(chapters(&window.app, &ids)[..2], ["|", "|"]);
    window.press(Named::Delete);
    assert_eq!(chapters(&window.app, &ids)[..4], ["-", "-", "-", "-"]);
    assert_eq!(chapters(&window.app, &ids)[4], before[4], "a job holds it");

    let (mut window, ids) = of();
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [1, 1, 0, 1, 0]);
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [0; 5]);
}

#[test]
fn the_row_of_an_attachment_opens_to_the_files_that_hold_it() {
    let (app, ids) = with_attachments();
    let font = session(&app, ids[0]).context().sources[0].attachments[0].clone();
    let arrow = bulk::AttachmentKey::of(&font).stop();
    let mut window = at_line(app, 4);
    for _ in 0..8 {
        if window.app.focus.at != arrow {
            window.press(Named::Tab);
        }
    }
    assert_eq!(window.app.focus.at, arrow);

    window.press(Named::Enter);
    window.press(Named::Tab);
    window.press(Named::Enter);
    assert_eq!(window.app.shown.file(), Some(ids[0]));
}

#[test]
fn the_attachments_heading_takes_the_keys_of_its_buttons() {
    let (app, ids) = with_attachments();
    let mut window = at_line(app, 4);
    let before = attachments(&window.app, &ids);
    window.press(Named::Space);
    let all = ["a.ttf|b.ttf", "a.ttf|cover.jpg", "", "cover.png", "a.ttf"];
    assert_eq!(attachments(&window.app, &ids), all);
    window.press(Named::Space);
    let none = ["", "", "", "", "a.ttf"];
    assert_eq!(attachments(&window.app, &ids), none);
    undo(&mut window);
    undo(&mut window);
    assert_eq!(attachments(&window.app, &ids), before);

    letter(&mut window, "e");
    let extracted = extractions(&window.app, &ids);
    assert!(extracted[0] > 0 && extracted[4] == 0, "{extracted:?}");
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [0; 5]);

    letter(&mut window, "a");
    assert!(window.app.dialog_open);
}

/// The name and the language of the AC-3 in each of `ids`
fn named(window: &Window, ids: &[FileId]) -> Vec<(String, String)> {
    let named = |id: &FileId| {
        let shown = shown_track(AC3, session(&window.app, *id)).unwrap();

        (
            shown.title.unwrap_or_default(),
            shown.language.unwrap_or_default().to_owned(),
        )
    };

    ids.iter().map(named).collect()
}

/// What `named` says of files whose AC-3 have `names` and `languages`
fn as_named<const N: usize>(names: [&str; N], languages: [&str; N]) -> Vec<(String, String)> {
    let pairs = names.iter().zip(languages);

    pairs
        .map(|(name, language)| ((*name).to_owned(), language.to_owned()))
        .collect()
}

const NO_NAMES: [&str; 4] = [""; 4];
const ENGLISH: [&str; 4] = ["en"; 4];

#[test]
fn f2_names_the_tracks_of_the_row_and_enter_goes_back_to_it() {
    let (mut window, ids) = that_differ();
    let at = window.cursor();
    window.press(Named::F2);
    // none of what is typed is a key of the table
    let before = kept(&window.app, ids[0]);
    type_text(&mut window, "led of excess");
    window.press(Named::Backspace);
    window.press(Named::Delete);
    assert_eq!(kept(&window.app, ids[0]), before);
    assert_eq!(extractions(&window.app, &ids), [0; 4]);
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, ENGLISH));

    window.press(Named::Enter);
    let names = ["led of exces", "led of exces", "", ""];
    assert_eq!(named(&window, &ids), as_named(names, ENGLISH));
    assert_eq!(window.app.focus, Focus::table(Seen::Shown));
    assert_eq!(window.cursor(), at);

    // the keys of the table act on the row again
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [1, 1, 0, 0]);
    undo(&mut window);
    undo(&mut window);
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, ENGLISH));

    // Escape gives up what was typed
    window.press(Named::F2);
    type_text(&mut window, "x");
    window.press(Named::Escape);
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, ENGLISH));
    window.press(Named::Escape);
    assert!(window.app.focus.on_table());
}

#[test]
fn the_titles_of_the_files_are_set_above_the_table() {
    let (mut window, ids) = that_differ();
    let clear = Id::new("bulk.titles.Clear titles");
    let has = |window: &mut Window, stop: &Id| {
        let stops = window.stops().stops;
        stops.iter().any(|of| of.id == *stop)
    };
    assert!(!has(&mut window, &clear), "no file has a title");

    let press = |window: &mut Window, button: &Id| {
        for _ in 0..6 {
            if window.app.focus.at != *button {
                window.key(Key::Named(Named::Tab), Modifiers::SHIFT);
            }
        }
        assert_eq!(window.app.focus.at, *button);
        window.press(Named::Enter);
    };
    press(&mut window, &Id::new("bulk.titles.Use file names"));
    assert_eq!(titles(&window.app, &ids), ["0", "1", "2", ""]);
    press(&mut window, &clear);
    assert_eq!(titles(&window.app, &ids), [""; 4]);
}

#[test]
fn a_heading_has_no_field_to_type_in() {
    let (mut window, _) = that_differ();
    window.press(Named::Home);
    window.press(Named::F2);
    letter(&mut window, "l");
    assert!(window.app.focus.on_table());
}

#[test]
fn l_picks_the_language_of_the_tracks_of_the_row() {
    let (mut window, ids) = that_differ();
    let at = window.cursor();
    letter(&mut window, "l");
    type_text(&mut window, "de");
    assert_eq!(extractions(&window.app, &ids), [0; 4]);
    window.press(Named::Enter);
    let german = ["de", "de", "en", "en"];
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, german));
    assert_eq!(window.app.focus, Focus::table(Seen::Shown));
    assert_eq!(window.cursor(), at);

    // Space acts on the row again, and does not open the box
    window.press(Named::Space);
    assert_eq!(keep_ac3(&window, &ids), [true; 4]);
    undo(&mut window);
    undo(&mut window);
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, ENGLISH));

    letter(&mut window, "l");
    type_text(&mut window, "fr");
    window.press(Named::Escape);
    assert_eq!(named(&window, &ids), as_named(NO_NAMES, ENGLISH));
    window.press(Named::Escape);
    assert!(window.app.focus.on_table());
}

#[test]
fn a_row_that_is_excluded_takes_no_name_no_language_and_no_flag() {
    let (window, ids) = that_differ();
    let mut window = at_line(window.app, 6);
    window.press(Named::Space);
    let before = will_change(&window.app);
    let kept_now: Vec<_> = ids.iter().map(|id| kept(&window.app, *id)).collect();
    window.press(Named::F2);
    for key in ["l", "f", "s", "c"] {
        letter(&mut window, key);
    }
    assert!(window.app.focus.on_table());
    undo(&mut window);
    let kept_then: Vec<_> = ids.iter().map(|id| kept(&window.app, *id)).collect();
    assert_ne!(kept_then, kept_now, "it was the only edit");
    assert_ne!(will_change(&window.app), before);
}

#[test]
fn a_name_that_no_key_changed_is_no_edit() {
    let (mut window, ids) = that_differ();
    let before = will_change(&window.app);
    window.press(Named::F2);
    let row = row_of(&window.app, ids[0], AC3);
    assert_eq!(window.app.focus.at, bulk::name_field(&row));
    window.press(Named::Enter);
    assert_eq!(will_change(&window.app), before);
    assert_eq!(window.app.focus, Focus::table(Seen::Shown));

    // and the field closes, so the keys act on the row
    window.press(Named::F2);
    window.press(Named::Escape);
    assert!(window.app.focus.on_table());
    letter(&mut window, "e");
    assert_eq!(extractions(&window.app, &ids), [1, 1, 0, 0]);
}

/// Six files, the third and the fourth of which ask which of their AC-3
/// goes. A job holds the fifth
fn that_ask() -> (Window, Vec<FileId>) {
    let tracks = |second| {
        vec![
            video(0),
            sound(1, "ac3", "en"),
            sound(2, second, "en"),
            subtitle(3),
        ]
    };
    let files = ["dts", "dts", "ac3", "ac3", "dts", "dts"].map(tracks);
    let (mut app, ids) = season(&files);
    hold(&mut app, ids[4]);
    press(&mut app, ids[0], 1, RowEdit::Keep(false));

    (Window::new(app), ids)
}

/// The stops of the pane beside the table, from the top down
fn beside(window: &mut Window) -> Vec<Id> {
    let stops = window.stops().stops.into_iter();
    let beside = stops.filter(|stop| stop.area == Area::Right);

    beside.map(|stop| stop.id).collect()
}

/// Takes the focus by Tab from the table to the pane beside it
fn tab_beside(window: &mut Window) {
    window.app.focus = Focus::table(Seen::Shown);
    while window.app.focus.area != Area::Right {
        window.press(Named::Tab);
    }
}

#[test]
fn tab_goes_down_the_review_through_every_button() {
    let (mut window, _) = that_ask();
    let drawn = beside(&mut window);
    tab_beside(&mut window);
    let mut reached = Vec::new();
    while window.app.focus.area == Area::Right {
        reached.push(window.app.focus.at.clone());
        window.press(Named::Tab);
    }
    assert_eq!(reached, drawn);
}

#[test]
fn the_focus_stays_in_the_review_when_the_button_it_was_on_goes() {
    let count = beside(&mut that_ask().0).len();
    let mut gone = 0;
    for at in 0..count {
        let (mut window, _) = that_ask();
        tab_beside(&mut window);
        for _ in 0..at {
            window.press(Named::Tab);
        }
        let pressed = window.app.focus.at.clone();
        window.press(Named::Space);
        // the name of a file opens it alone
        if window.app.shown != Shown::Selection {
            continue;
        }

        let left = beside(&mut window);
        gone += usize::from(!left.contains(&pressed));
        window.press(Named::ArrowDown);
        assert!(left.contains(&window.app.focus.at), "{pressed:?}");
        assert_eq!(window.app.focus.seen, Seen::Shown);
    }
    assert!(gone > 0, "the answers, the job in the queue and Apply");
}

#[test]
fn the_shortcuts_of_the_window_act_from_the_table_too() {
    let (mut window, ids) = that_differ();
    let before = will_change(&window.app);
    // with a modifier held they are no keys of the table
    for held in ["a", "d", "e", "l"] {
        window.key(Key::Character(held.into()), Modifiers::COMMAND);
    }
    assert_eq!(will_change(&window.app), before);
    assert!(window.app.focus.on_table());

    letter(&mut window, "f");
    window.key(Key::Named(Named::Enter), Modifiers::COMMAND);
    assert_eq!(window.app.queue, &ids[..2]);
}
