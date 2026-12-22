use super::Keeping;
use super::test_season::{Episode, commentary, episode, files, forced, hevc, pgs, sound};
use crate::probe::Track;
use crate::spec::{AudioCodec, Edit, TrackFlag, TrackRef};

/// What each file of `season` loses when `excluded` go, each the file and
/// the track: `1: its last audio`
fn lost(season: &[Episode], excluded: &[(usize, u64)]) -> Vec<String> {
    let excluded: Vec<(usize, TrackRef)> = (excluded.iter())
        .map(|(file, track)| (*file, TrackRef::input(*track)))
        .collect();

    let mut keeping = Keeping::of(&files(season), &excluded);
    let lost_by = |place: usize| {
        let own = excluded.iter().filter(|(file, _)| *file == place);
        let own: Vec<TrackRef> = own.map(|(_, track)| *track).collect();
        let lost = keeping.lost_by(place, &own).into_iter();

        lost.map(move |loss| format!("{place}: {loss}"))
            .collect::<Vec<_>>()
    };

    (0..season.len()).flat_map(lost_by).collect()
}

/// Track `track` of each of the first `files` files
fn in_first(files: usize, track: u64) -> Vec<(usize, u64)> {
    (0..files).map(|file| (file, track)).collect()
}

fn ac3(language: &str) -> Track {
    sound("ac3", 6, language, "")
}

fn truehd(language: &str) -> Track {
    sound("truehd", 8, language, "")
}

/// The first finding of the second review: most files lose their English,
/// and those are the ones to ask about
#[test]
fn files_left_with_a_dub_are_told_though_most_are() {
    let season: Vec<Episode> = (0..20)
        .map(|file| match file < 12 {
            true => episode(vec![ac3("en"), ac3("de")]),
            false => episode(vec![ac3("en"), ac3("de"), truehd("en")]),
        })
        .collect();

    let expected: Vec<String> = (0..12)
        .map(|file| format!("{file}: its last main audio in en"))
        .collect();
    assert_eq!(lost(&season, &in_first(20, 0)), expected);
}

#[test]
fn a_file_that_loses_its_only_audio_is_told_while_another_keeps_some() {
    let season = [
        episode(vec![hevc(), ac3("en")]),
        episode(vec![hevc(), ac3("en"), truehd("en")]),
    ];

    assert_eq!(lost(&season, &in_first(2, 1)), ["0: its last audio"]);
}

#[test]
fn a_file_left_with_a_commentary_loses_its_main_audio() {
    let season = [
        episode(vec![ac3("en"), commentary(sound("ac3", 2, "en", ""))]),
        episode(vec![ac3("en"), sound("ac3", 2, "en", "Cast commentary")]),
        episode(vec![ac3("en"), sound("ac3", 2, "en", "Descriptive audio")]),
        episode(vec![ac3("en"), truehd("en")]),
    ];

    assert_eq!(
        lost(&season, &in_first(4, 0)),
        [
            "0: its last main audio",
            "1: its last main audio",
            "2: its last main audio",
        ]
    );
}

/// `Exclude all`, or a dub dropped from the whole season, is meant
#[test]
fn nothing_is_lost_when_no_file_keeps_it() {
    let season = [
        episode(vec![ac3("en"), ac3("de")]),
        episode(vec![ac3("en"), ac3("de")]),
        episode(vec![ac3("en")]),
    ];
    let all = [(0, 0), (0, 1), (1, 0), (1, 1), (2, 0)];

    assert_eq!(lost(&season, &in_first(2, 1)), [""; 0]);
    assert_eq!(lost(&season, &all), [""; 0]);
}

/// The dub is on two rows. The first press leaves it in some files, and the
/// second in none
#[test]
fn a_loss_ends_once_the_other_files_lose_it_too() {
    let season = [
        episode(vec![ac3("en"), ac3("de")]),
        episode(vec![ac3("en"), truehd("de")]),
    ];

    assert_eq!(lost(&season, &[(0, 1)]), ["0: its last main audio in de"]);
    assert_eq!(lost(&season, &[(0, 1), (1, 1)]), [""; 0]);
}

/// A French film between English ones
#[test]
fn a_file_does_not_lose_what_it_never_had() {
    let season = [
        episode(vec![ac3("fr"), commentary(ac3("fr"))]),
        episode(vec![ac3("en"), commentary(ac3("en"))]),
        episode(vec![truehd("en"), ac3("en")]),
    ];

    assert_eq!(lost(&season, &[(0, 1), (1, 1)]), [""; 0]);
}

#[test]
fn the_last_full_subtitles_in_a_language_are_told() {
    let season = [
        episode(vec![ac3("en"), pgs("en", ""), forced(pgs("en", ""))]),
        episode(vec![ac3("en"), pgs("en", ""), pgs("en", "SDH")]),
        episode(vec![ac3("en"), pgs("en", ""), pgs("de", "")]),
    ];

    assert_eq!(
        lost(&season, &in_first(3, 1)),
        [
            "0: its last full subtitles in en",
            "2: its last full subtitles in en",
        ]
    );
    // forced subtitles are not missed
    assert_eq!(lost(&season, &[(0, 2)]), [""; 0]);
}

/// The second finding of the first review: the name of a full subtitle says
/// signs. It is not left out for its name, and does not stand in for a full
/// one either
#[test]
fn a_subtitle_that_only_its_name_calls_forced_counts_when_it_is_the_last() {
    let season = [
        episode(vec![ac3("en"), pgs("en", "Full + Signs & Songs")]),
        episode(vec![ac3("en"), pgs("en", ""), pgs("en", "Signs")]),
        episode(vec![ac3("en"), pgs("en", "")]),
    ];

    assert_eq!(
        lost(&season, &[(0, 1), (1, 1)]),
        [
            "0: its last full subtitles in en",
            "1: its last full subtitles in en",
        ]
    );
}

/// The tracks count as their edits make them, and an excluded one is gone
#[test]
fn edits_made_before_count() {
    let pair = || episode(vec![ac3("en"), sound("ac3", 2, "", "")]);
    let mut season = [pair(), pair(), pair(), pair()];
    season[0].spec.tracks[1].language = Some("eng".to_owned());
    let commentary = &mut season[1].spec.tracks[1];
    commentary.language = Some("en".to_owned());
    *commentary.flag_mut(TrackFlag::Commentary) = Some(true);
    season[2].spec.tracks.remove(1);
    let named = &mut season[3].spec.tracks[1];
    named.language = Some("en".to_owned());
    named.name = Edit::Set("Commentary".to_owned());

    assert_eq!(
        lost(&season, &[(1, 0), (2, 0), (3, 0)]),
        [
            "1: its last main audio",
            "2: its last audio",
            "3: its last main audio",
        ]
    );
}

#[test]
fn a_copy_that_stays_stands_in_for_its_track() {
    let mut with_copy = episode(vec![truehd("en")]).with_copy(0, AudioCodec::Ac3);
    let probe = with_copy.context.clone();
    (with_copy.spec)
        .keep_derived(TrackRef::input(0).nth_derived(1), &probe.sources)
        .expect("a copy of the file's track");
    let season = [with_copy, episode(vec![truehd("en"), ac3("en")])];

    assert_eq!(lost(&season, &in_first(2, 0)), [""; 0]);
}
