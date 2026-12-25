//! Keeping only some of the languages of the audio or of the subtitles

use iced::widget::{Id, column, row, text};
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::TrackRef;

use super::Message;
use super::edits::{Reach, compared};
use crate::files::{FileId, Files, Session};
use crate::focus::{Area, Focus};
use crate::jobs::plural;
use crate::theme::{self, Element};
use crate::widgets::{self, small_button};
use crate::workbench::set::language_of;
use crate::workbench::table::STRIP_PADDING;

/// The languages the user is choosing from, while the strip is open
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub kind: TrackKind,
    /// The tags of the languages that are to go
    pub cleared: Vec<String>,
}

impl Filter {
    /// Clears `tag`, or takes it back
    pub fn toggle(&mut self, tag: &str) {
        match self.cleared.iter().position(|of| of == tag) {
            Some(at) => {
                self.cleared.remove(at);
            }
            None => self.cleared.push(tag.to_owned()),
        }
    }
}

/// The kept tracks of `kind` in the file of `session`, each with the
/// language that the table shows for it
fn kept(session: &Session, kind: TrackKind) -> impl Iterator<Item = (TrackRef, String)> {
    let (edits, context) = (session.edits(), session.context());
    let of_kind = edits.spec.tracks.iter().filter(move |t| t.kind == kind);

    of_kind.filter_map(move |selection| {
        let language = language_of(selection, &context.sources)?;

        Some((selection.track_ref(), language))
    })
}

/// The tracks that go with the languages `filter` clears. A copy goes with
/// the track it is made from
fn goes(session: &Session, filter: &Filter) -> Vec<TrackRef> {
    let kept: Vec<(TrackRef, String)> = kept(session, filter.kind).collect();
    let cleared = |track: TrackRef| {
        let language = kept.iter().find(|(of, _)| *of == track);
        language.is_some_and(|(_, language)| filter.cleared.contains(language))
    };
    let left_out = &session.edits().left_out;
    let tracks = kept.iter().map(|(track, _)| *track);
    let tracks = tracks.filter(|track| !left_out.contains(track));

    tracks
        .filter(|&track| cleared(track) || (track.is_derived() && cleared(track.base())))
        .collect()
}

/// What the edit of `filter` reaches in `selected`
pub fn reach(files: &Files, selected: &[FileId], filter: &Filter) -> Reach {
    let tracks = compared(files, selected).into_iter();
    let tracks = tracks.map(|(file, session)| (file, goes(session, filter)));

    Reach {
        about: format!("{} in {}", filter.kind, names(&filter.cleared)),
        by_order: false,
        tracks: tracks.filter(|(_, tracks)| !tracks.is_empty()).collect(),
        unclear: Vec::new(),
    }
}

/// `de`, `de and fr`, or `de, fr and it`
fn names(tags: &[String]) -> String {
    let names: Vec<&str> = tags.iter().map(|tag| name(tag)).collect();
    match &names[..] {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn name(tag: &str) -> &str {
    match tag {
        "und" => "no language",
        tag => tag,
    }
}

/// Every language of the kept tracks of `kind`, with how many files have it.
/// The ones that most files have come first, and no language comes last
fn counts(sessions: &[&Session], kind: TrackKind) -> Vec<(String, usize)> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for session in sessions {
        let mut here: Vec<String> = kept(session, kind).map(|(_, language)| language).collect();
        here.sort_unstable();
        here.dedup();
        for language in here {
            match counts.iter_mut().find(|(of, _)| *of == language) {
                Some((_, count)) => *count += 1,
                None => counts.push((language, 1)),
            }
        }
    }
    counts.sort_by(|(a, of_a), (b, of_b)| {
        (a == "und", std::cmp::Reverse(of_a), a).cmp(&(b == "und", std::cmp::Reverse(of_b), b))
    });

    counts
}

/// Whether the kept tracks of `kind` have more than one language
pub fn differ(sessions: &[&Session], kind: TrackKind) -> bool {
    counts(sessions, kind).len() > 1
}

/// The strip that `filter` is chosen in, under the heading of its kind
pub fn view<'a>(filter: &Filter, sessions: &[&Session], focus: &Focus) -> Element<'a, Message> {
    let all = sessions.len();
    let languages = counts(sessions, filter.kind).into_iter();
    let languages = languages.map(|(tag, count)| {
        let kept = !filter.cleared.contains(&tag);
        let words = format!("{} · {count} of {all}", name(&tag));
        let id = Id::from(format!("bulk.language.{tag}"));
        let language = small_button(words)
            .on_press(Message::ToggleLanguage(tag))
            .style(theme::button::pill(kept));

        focus.control(Area::Workbench, id, language)
    });

    let tracks: usize = sessions.iter().map(|of| goes(of, filter).len()).sum();
    let words = match filter.cleared.is_empty() {
        true => "Exclude".to_owned(),
        false => {
            let tracks = plural(tracks, "track");
            format!("Exclude {} · {tracks}", names(&filter.cleared))
        }
    };
    let exclude = small_button(words)
        .on_press_maybe((tracks > 0).then_some(Message::ExcludeLanguages))
        .style(theme::button::secondary);
    let exclude = focus.control_if(
        tracks > 0,
        Area::Workbench,
        "bulk.languages.exclude",
        exclude,
    );
    let cancel = small_button("Cancel")
        .on_press(Message::Languages(None))
        .style(theme::button::secondary);
    let cancel = focus.control(Area::Workbench, "bulk.languages.cancel", cancel);

    let words = text("Press the languages that are to go.")
        .size(theme::text::SMALL)
        .wrapping(text::Wrapping::WordOrGlyph);
    let content = column![
        words,
        row(languages).spacing(4).wrap(),
        row![exclude, cancel].spacing(6).wrap()
    ]
    .spacing(8);

    widgets::strip_with(content.into(), |t| t.accent, STRIP_PADDING)
}

/// The button that opens the strip for `kind`, or closes it while `open`
pub fn opener<'a>(
    kind: TrackKind,
    open: bool,
    enabled: bool,
    focus: &Focus,
) -> Element<'a, Message> {
    let press = Message::Languages((!open).then_some(kind));
    let opener = small_button("Languages")
        .on_press_maybe((open || enabled).then_some(press))
        .style(theme::button::secondary);

    focus.control_if(
        open || enabled,
        Area::Workbench,
        Id::from(format!("bulk.languages.{kind}")),
        opener,
    )
}

#[cfg(test)]
mod tests {
    use remuxkit_core::probe::Track;
    use remuxkit_core::testing::{audio, subtitle, video};

    use super::*;
    use crate::bulk::State;
    use crate::bulk::testing::rail;
    use crate::files::Probe;

    fn sound(id: u32, language: Option<&str>) -> Track {
        let mut track = audio(id);
        if let Track::Audio(audio) = &mut track {
            audio.common.language = language.map(str::to_owned);
        }
        track
    }

    fn sessions(files: &Files) -> Vec<&Session> {
        let read = files.iter().filter_map(|file| match &file.probe {
            Probe::Ready(session) => Some(&**session),
            _ => None,
        });

        read.collect()
    }

    /// The tracks each file keeps, and how many questions it has
    fn left(files: &Files) -> Vec<(Vec<u64>, usize)> {
        let of = |session: &Session| {
            let edits = session.edits();
            let kept = edits.spec.tracks.iter().map(|track| track.track_ref().id);

            (kept.collect(), edits.questions.len())
        };

        sessions(files).into_iter().map(of).collect()
    }

    fn exclude(files: &mut Files, tags: &[&str]) {
        let mut state = State::default();
        state.select(files.iter().map(|file| file.id).collect());
        state.choose_languages(Some(TrackKind::Audio));
        tags.iter().for_each(|tag| state.toggle_language(tag));
        state.exclude_languages(files);
    }

    #[test]
    fn the_cleared_languages_go_and_everything_else_stays() {
        let file = || {
            vec![
                video(0),
                sound(1, Some("en")),
                sound(2, Some("de")),
                sound(3, Some("fr")),
                subtitle(4),
            ]
        };
        let mut files = rail(&[file(), file()]);
        exclude(&mut files, &["de", "fr"]);

        assert_eq!(left(&files), vec![(vec![0, 1, 4], 0); 2]);
    }

    #[test]
    fn a_film_in_no_other_language_asks_before_it_loses_its_audio() {
        let english = || vec![video(0), sound(1, Some("en")), sound(2, Some("fr"))];
        let french = vec![video(0), sound(1, Some("fr"))];
        let mut files = rail(&[english(), english(), french]);
        exclude(&mut files, &["fr"]);

        assert_eq!(
            left(&files),
            [(vec![0, 1], 0), (vec![0, 1], 0), (vec![0, 1], 1)]
        );
    }

    #[test]
    fn a_language_is_counted_once_in_a_file_and_no_language_comes_last() {
        let files = rail(&[
            vec![sound(1, None), sound(2, Some("en")), sound(3, Some("en"))],
            vec![sound(1, None), sound(2, Some("en"))],
            vec![sound(1, None), sound(2, Some("de"))],
        ]);
        let counts = counts(&sessions(&files), TrackKind::Audio);
        let counts: Vec<_> = counts.iter().map(|(tag, count)| (&**tag, *count)).collect();

        assert_eq!(counts, [("en", 2), ("de", 1), ("und", 3)]);
    }

    #[test]
    fn the_languages_that_go_are_named_as_a_list() {
        let names = |tags: &[&str]| {
            let tags: Vec<String> = tags.iter().map(|tag| (*tag).to_owned()).collect();
            names(&tags)
        };
        assert_eq!(names(&["de"]), "de");
        assert_eq!(names(&["de", "und"]), "de and no language");
        assert_eq!(names(&["de", "fr", "it"]), "de, fr and it");
    }
}
