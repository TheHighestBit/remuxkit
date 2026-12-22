use super::{BulkFile, Row, rows};
use crate::plan::PlanContext;
use crate::probe::{DvProfile, Enhancement, Track, TrackCommon};
use crate::spec::{RemuxSpec, TrackRef, TrackSelection};
use crate::testing::{audio, matroska_info, plan_context, subtitle, video, wide_pq_dolby_vision};

/// A file of a season, as its session holds it
struct Episode {
    context: PlanContext,
    spec: RemuxSpec,
    order: Vec<TrackRef>,
}

/// An episode of `tracks`, each at the place it is given
fn episode(tracks: Vec<Track>) -> Episode {
    let tracks = (tracks.into_iter().zip(0..))
        .map(|(mut track, index)| {
            track.common_mut().expect("a selectable track").index = index;
            track
        })
        .collect();
    let probe = matroska_info(tracks);
    let spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

    Episode {
        order: spec.tracks.iter().map(TrackSelection::track_ref).collect(),
        spec,
        context: plan_context(&probe),
    }
}

impl Episode {
    /// The episode with the tracks of `other` added to it
    fn with_borrowed(mut self, other: &Episode) -> Episode {
        let probe = other.context.sources[0].clone();
        let source = (self.spec)
            .add_extra("other.mkv".into(), &probe)
            .expect("tracks to borrow");
        let borrowed = self.spec.tracks.iter().map(TrackSelection::track_ref);
        self.order
            .extend(borrowed.filter(|track| track.source == source));
        self.context.sources.push(probe);

        self
    }
}

fn rows_of(season: &[Episode]) -> Vec<Row> {
    let files: Vec<BulkFile<'_>> = (season.iter())
        .map(|episode| BulkFile {
            context: &episode.context,
            spec: &episode.spec,
            order: &episode.order,
        })
        .collect();

    rows(&files)
}

/// Each row as the table names it, with the track it has in each file: `PGS
/// en: 0#2 1#3`. The files that are unclear follow with all their tracks
fn table(season: &[Episode]) -> Vec<String> {
    let line = |row: &Row| {
        let mut line = format!("{}:", row.key);
        for (file, track) in &row.members {
            line += &format!(" {file}#{track}");
        }
        for (file, tracks) in &row.unclear {
            line += &format!(" {file}?{tracks:?}");
        }
        line
    };

    rows_of(season).iter().map(line).collect()
}

fn with(mut track: Track, edit: impl FnOnce(&mut TrackCommon)) -> Track {
    edit(track.common_mut().expect("a selectable track"));

    track
}

/// An audio track of `codec` with the channels, the language and the name
/// given. An empty name is none
fn sound(codec: &str, channels: u32, language: &str, name: &str) -> Track {
    let mut track = named(audio(0), codec, language, name);
    if let Track::Audio(audio) = &mut track {
        audio.channels = Some(channels);
    }

    track
}

fn pgs(language: &str, name: &str) -> Track {
    named(subtitle(0), "hdmv_pgs_subtitle", language, name)
}

fn named(track: Track, codec: &str, language: &str, name: &str) -> Track {
    with(track, |common| {
        common.codec = codec.to_owned();
        common.language = (!language.is_empty()).then(|| language.to_owned());
        common.title = (!name.is_empty()).then(|| name.to_owned());
    })
}

fn commentary(track: Track) -> Track {
    with(track, |common| common.commentary = true)
}

fn forced(track: Track) -> Track {
    with(track, |common| common.forced = true)
}

fn hevc() -> Track {
    named(video(0), "hevc", "", "")
}

#[test]
fn a_row_holds_the_track_of_each_file_whatever_its_place() {
    let season = [
        episode(vec![
            hevc(),
            sound("truehd", 8, "eng", ""),
            sound("ac3", 6, "eng", ""),
        ]),
        episode(vec![
            hevc(),
            sound("ac3", 6, "eng", ""),
            sound("truehd", 8, "eng", ""),
        ]),
        episode(vec![sound("ac3", 6, "eng", ""), hevc()]),
    ];

    assert_eq!(
        table(&season),
        [
            "HEVC 1080p: 0#0 1#0 2#1",
            "AC-3 5.1 en: 0#2 1#1 2#0",
            "TrueHD 7.1 en: 0#1 1#2",
        ]
    );
}

/// `5.1(side)` is `5.1`, `eng` is `en`, and a track without a tag is `und`.
/// What else differs is shown on the row and splits none
#[test]
fn tracks_that_differ_in_what_a_row_shows_stay_together() {
    let mut side = sound("ac3", 6, "en", "Surround");
    if let Track::Audio(audio) = &mut side {
        audio.channel_layout = Some("5.1(side)".to_owned());
        audio.sample_rate = Some(48_000);
        audio.bit_depth = Some(24);
        let common = &mut audio.common;
        (common.default, common.original) = (true, true);
        (common.bit_rate, common.uid) = (Some(640_000), Some(7));
    }
    let season = [
        episode(vec![side, pgs("", "")]),
        episode(vec![sound("ac3", 6, "eng", ""), pgs("und", "")]),
    ];

    assert_eq!(table(&season), ["AC-3 5.1 en: 0#0 1#0", "PGS und: 0#1 1#1"]);
}

#[test]
fn each_part_of_the_key_splits_a_row() {
    let dts_hd = |channels| {
        let mut track = sound("dts", channels, "en", "");
        if let Track::Audio(audio) = &mut track {
            audio.profile = Some("DTS-HD MA".to_owned());
        }
        track
    };
    let season = [
        sound("dts", 6, "en", ""),
        dts_hd(6),
        dts_hd(8),
        sound("dts", 6, "de", ""),
        sound("dts", 6, "en-GB", ""),
        commentary(sound("dts", 6, "en", "")),
        sound("dts", 6, "en", "Commentary by the crew"),
    ]
    .map(|track| episode(vec![track]));

    assert_eq!(
        table(&season),
        [
            "DTS 5.1 en: 0#0",
            "DTS-HD MA 5.1 en: 1#0",
            "DTS-HD MA 7.1 en: 2#0",
            "DTS 5.1 de: 3#0",
            "DTS 5.1 en-GB: 4#0",
            "DTS 5.1 commentary en: 5#0",
            "DTS 5.1 en · commentary by name: 6#0",
        ]
    );
}

#[test]
fn a_video_row_goes_by_codec_size_and_hdr_with_its_layer() {
    let uhd = |layer| {
        let mut track = wide_pq_dolby_vision(0, DvProfile::P7, 7, layer);
        if let Track::Video(video) = &mut track {
            (video.width, video.height) = (3840, 2160);
        }
        named(track, "hevc", "en", "")
    };
    let season = [
        episode(vec![uhd(Some(Enhancement::Mel))]),
        episode(vec![uhd(Some(Enhancement::Fel))]),
        episode(vec![with(uhd(Some(Enhancement::Mel)), |common| {
            common.language = Some("ja".to_owned());
        })]),
        episode(vec![hevc()]),
    ];

    assert_eq!(
        table(&season),
        [
            "HEVC 4K · DV P7 MEL: 0#0 2#0",
            "HEVC 4K · DV P7 FEL: 1#0",
            "HEVC 1080p: 3#0",
        ]
    );
}

/// The first finding of the first review. Episode 3 has two commentaries
/// that nothing tells apart
#[test]
fn a_file_with_more_alike_tracks_than_the_others_is_unclear() {
    let stereo = || commentary(sound("ac3", 2, "en", ""));
    let season = [
        episode(vec![hevc(), stereo()]),
        episode(vec![hevc(), stereo()]),
        episode(vec![hevc(), stereo(), stereo()]),
        episode(vec![hevc()]),
    ];

    assert_eq!(
        table(&season),
        [
            "HEVC 1080p: 0#0 1#0 2#0 3#0",
            "AC-3 2.0 commentary en: 0#1 1#1 2?[1, 2]",
        ]
    );
}

/// The second finding of the first review. Excluding the forced row would
/// take the only subtitles of episode 2
#[test]
fn a_full_subtitle_named_for_its_signs_does_not_join_the_forced_ones() {
    let season = [
        episode(vec![pgs("en", ""), forced(pgs("en", ""))]),
        episode(vec![pgs("en", "Full + Signs & Songs")]),
    ];

    assert_eq!(
        table(&season),
        [
            "PGS en: 0#0",
            "PGS forced en: 0#1",
            "PGS en · forced by name: 1#0",
        ]
    );
}

/// The third finding of the first review. Episode 2 has the two the other
/// way round, and episode 3 names them otherwise
#[test]
fn tracks_with_names_are_told_apart_by_them_and_never_by_order() {
    let stereo = |name| sound("ac3", 2, "en", name);
    let season = [
        episode(vec![stereo("Stereo"), stereo("Director and cast")]),
        episode(vec![stereo("Director and cast"), stereo("Stereo")]),
        episode(vec![stereo("The makers"), stereo("Original mix")]),
        episode(vec![stereo("Stereo")]),
    ];

    assert_eq!(
        table(&season),
        [
            "AC-3 2.0 en · `Stereo`: 0#0 1#1 3#0",
            "AC-3 2.0 en · `Director and cast`: 0#1 1#0",
            "AC-3 2.0 en · `The makers`: 2#0",
            "AC-3 2.0 en · `Original mix`: 2#1",
        ]
    );
    assert!(rows_of(&season).iter().all(|row| !row.by_order()));
}

/// Two pairs whose names agree within each file, and not between the files
#[test]
fn pairs_with_other_names_are_not_matched_by_their_order() {
    let season = [
        episode(vec![pgs("en", ""), pgs("en", "")]),
        episode(vec![pgs("en", "English"), pgs("en", "English")]),
    ];

    assert_eq!(
        table(&season),
        [
            "PGS en · 1st: 0#0",
            "PGS en · 2nd: 0#1",
            "PGS en · `English` · 1st: 1#0",
            "PGS en · `English` · 2nd: 1#1",
        ]
    );
    assert!(rows_of(&season).iter().all(|row| !row.by_order()));
}

/// The fifth finding of the first review. Files without such a track do not
/// count
#[test]
fn as_many_alike_tracks_in_every_file_go_by_their_order() {
    let pair = || episode(vec![hevc(), pgs("en", ""), pgs("en", "")]);
    let season = [pair(), pair(), episode(vec![hevc()])];

    assert_eq!(
        table(&season),
        [
            "HEVC 1080p: 0#0 1#0 2#0",
            "PGS en · 1st: 0#1 1#1",
            "PGS en · 2nd: 0#2 1#2",
        ]
    );
    let by_order: Vec<bool> = rows_of(&season).iter().map(Row::by_order).collect();
    assert_eq!(by_order, [false, true, true]);
}

#[test]
fn a_tie_leaves_every_file_unclear() {
    let season = [
        episode(vec![pgs("en", "")]),
        episode(vec![pgs("en", ""), pgs("en", "")]),
    ];

    assert_eq!(table(&season), ["PGS en: 0?[0] 1?[0, 1]"]);
}

/// The files with fewer than usual are unclear on both rows
#[test]
fn a_file_with_one_of_a_usual_pair_is_unclear_on_each_row_of_the_pair() {
    let pair = || episode(vec![pgs("en", ""), pgs("en", "")]);
    let season = [pair(), episode(vec![pgs("en", "")]), pair()];

    assert_eq!(
        table(&season),
        ["PGS en · 1st: 0#0 2#0 1?[0]", "PGS en · 2nd: 0#1 2#1 1?[0]"]
    );
}

#[test]
fn rows_of_every_file_come_first_and_the_others_by_falling_count() {
    let (en, de, fr, ja) = (pgs("en", ""), pgs("de", ""), pgs("fr", ""), pgs("ja", ""));
    let season = [
        episode(vec![
            ja.clone(),
            de.clone(),
            en.clone(),
            sound("ac3", 6, "en", ""),
        ]),
        episode(vec![en.clone(), de.clone(), fr.clone(), hevc()]),
        episode(vec![de, fr, en]),
    ];

    let titles: Vec<String> = rows_of(&season)
        .iter()
        .map(|row| row.key.to_string())
        .collect();

    assert_eq!(
        titles,
        [
            "HEVC 1080p",
            "AC-3 5.1 en",
            "PGS de",
            "PGS en",
            "PGS fr",
            "PGS ja"
        ]
    );
}

/// The order that the user gave the first file's rows is the table's
#[test]
fn the_rows_follow_the_first_file_as_it_is_ordered_now() {
    let mut season = [
        episode(vec![pgs("en", ""), pgs("de", "")]),
        episode(vec![pgs("en", ""), pgs("de", "")]),
    ];
    season[0].order.reverse();

    assert_eq!(table(&season), ["PGS de: 0#1 1#1", "PGS en: 0#0 1#0"]);
}

#[test]
fn moving_a_track_does_not_change_which_one_is_first() {
    let pair = || episode(vec![pgs("en", ""), pgs("en", "")]);
    let mut season = [pair(), pair()];
    season[1].order.reverse();

    assert_eq!(
        table(&season),
        ["PGS en · 1st: 0#0 1#0", "PGS en · 2nd: 0#1 1#1"]
    );
}

/// A subtitle added to each file is not one the files came with
#[test]
fn an_added_track_has_a_row_of_its_own() {
    let subs = episode(vec![pgs("en", "")]);
    let season = [
        episode(vec![pgs("en", "")]).with_borrowed(&subs),
        episode(vec![pgs("en", "")]),
        episode(vec![hevc()]).with_borrowed(&subs),
    ];

    assert_eq!(
        table(&season),
        [
            "HEVC 1080p: 2#0",
            "PGS en: 0#0 1#0",
            "PGS en · added: 0#A0 2#A0",
        ]
    );
}
