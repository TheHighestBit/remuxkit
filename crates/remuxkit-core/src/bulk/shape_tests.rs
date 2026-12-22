use super::test_season::{Episode, commentary, episode, forced, hevc, named, pgs, sound, with};
use super::{Shape, compare_shapes, output_shape};
use crate::probe::{DvProfile, Enhancement, Track};
use crate::spec::{
    AudioCodec, AudioEncode, AudioIntents, Destination, DolbyVision, Downmix, DvTarget, Edit,
    Hdr10Plus, Intents, TrackFlag, TrackRef, TrackTransform, VideoCodec, VideoIntents,
};
use crate::testing::{fixture, hdr10, subtitle, svt_av1_encode, wide_pq_dolby_vision, x265_encode};

fn shape(episode: &Episode) -> Shape {
    output_shape(&episode.spec, &episode.context)
}

/// The shape as the review shows it
fn comes_out(episode: &Episode) -> String {
    shape(episode).to_string()
}

/// The groups of `season`: the files, the shape, and how it differs
fn groups(season: &[Episode]) -> Vec<(Vec<usize>, String, Option<String>)> {
    let shapes: Vec<Shape> = season.iter().map(shape).collect();

    (compare_shapes(&shapes).iter())
        .map(|group| {
            (
                group.files.clone(),
                group.shape.to_string(),
                group.differs(),
            )
        })
        .collect()
}

fn transformed(mut episode: Episode, track: u64, intents: Intents) -> Episode {
    episode.spec.transforms.push(TrackTransform {
        track: TrackRef::input(track),
        intents,
    });

    episode
}

fn encoded_audio(codec: AudioCodec, downmix: Option<Downmix>) -> Intents {
    Intents::Audio(AudioIntents {
        encode: Some(AudioEncode {
            codec,
            bitrate_kbps: Some(192),
            downmix,
        }),
        ..AudioIntents::default()
    })
}

fn dolby_vision(target: DvTarget) -> Intents {
    Intents::Video(VideoIntents {
        dolby_vision: Some(DolbyVision {
            target,
            ..DolbyVision::default()
        }),
        ..VideoIntents::default()
    })
}

fn p7(layer: Enhancement) -> Track {
    wide_pq_dolby_vision(0, DvProfile::P7, 7, Some(layer))
}

fn p8_1() -> Track {
    wide_pq_dolby_vision(0, DvProfile::P8 { compat_id: 1 }, 8, None)
}

/// The lines of the doc: seven files alike, and one whose other sound is
/// DTS-HD MA
#[test]
fn an_episode_with_another_sound_stands_apart_and_says_how() {
    let usual = || {
        episode(vec![
            hevc(),
            sound("ac3", 6, "en", ""),
            sound("truehd", 8, "en", ""),
            pgs("en", ""),
            pgs("en", ""),
        ])
    };
    let mut dts = sound("dts", 6, "en", "");
    if let Track::Audio(audio) = &mut dts {
        audio.profile = Some("DTS-HD MA".to_owned());
    }
    let mut season: Vec<Episode> = (0..7).map(|_| usual()).collect();
    season.insert(
        6,
        episode(vec![
            hevc(),
            sound("ac3", 6, "en", ""),
            dts,
            pgs("en", ""),
            pgs("en", ""),
        ]),
    );

    let video = comes_out(&episode(vec![hevc()]));
    assert_eq!(
        groups(&season),
        [
            (
                vec![0, 1, 2, 3, 4, 5, 7],
                format!("{video} · AC-3 5.1 en · TrueHD 7.1 en · 2 PGS en"),
                None,
            ),
            (
                vec![6],
                format!("{video} · AC-3 5.1 en · DTS-HD MA 5.1 en · 2 PGS en"),
                Some("without TrueHD 7.1 en, with DTS-HD MA 5.1 en".to_owned()),
            ),
        ]
    );
}

/// The files of a season come in with Dolby Vision of every kind, and leave
/// alike
#[test]
fn files_that_come_in_unlike_and_leave_alike_are_one_group() {
    let to_81 = || dolby_vision(DvTarget::Profile81);
    let season = [
        transformed(episode(vec![p7(Enhancement::Fel)]), 0, to_81()),
        transformed(episode(vec![p7(Enhancement::Mel)]), 0, to_81()),
        episode(vec![p8_1()]),
    ];

    let groups = groups(&season);

    assert_eq!(groups.len(), 1, "{groups:?}");
    assert!(groups[0].1.ends_with("DV P8.1"), "{groups:?}");
}

/// A file the edit did not reach is what the lines are for
#[test]
fn a_file_that_keeps_its_enhancement_layer_stands_apart() {
    let to_81 = || dolby_vision(DvTarget::Profile81);
    let season = [
        transformed(episode(vec![p7(Enhancement::Mel)]), 0, to_81()),
        episode(vec![p7(Enhancement::Fel)]),
        transformed(episode(vec![p7(Enhancement::Mel)]), 0, to_81()),
    ];

    let groups = groups(&season);

    assert_eq!(groups[1].0, [1]);
    let differs = groups[1].2.as_deref().expect("a difference");
    assert!(
        differs.contains("without") && differs.ends_with("DV P7 FEL"),
        "{differs}"
    );
}

#[test]
fn removed_dolby_vision_leaves_the_hdr10_of_the_picture() {
    let removed = transformed(
        episode(vec![p7(Enhancement::Fel)]),
        0,
        dolby_vision(DvTarget::Removed),
    );

    let out = comes_out(&removed);

    assert!(out.ends_with(" HDR10"), "{out}");
    assert!(!out.contains("DV"), "{out}");
}

#[test]
fn dropped_hdr10plus_leaves_hdr10() {
    let with_hdr10plus = || {
        let probe = fixture("expanse-s02e01");
        episode(vec![probe.tracks[0].clone()])
    };
    let dropped = Intents::Video(VideoIntents {
        hdr10plus: Some(Hdr10Plus::Drop),
        ..VideoIntents::default()
    });

    assert!(comes_out(&with_hdr10plus()).ends_with(" HDR10+"));
    assert!(comes_out(&transformed(with_hdr10plus(), 0, dropped)).ends_with(" HDR10"));
}

#[test]
fn an_encoded_picture_has_the_codec_of_its_encode() {
    for (encode, codec) in [
        (svt_av1_encode(), VideoCodec::Av1),
        (x265_encode(), VideoCodec::Hevc),
    ] {
        let set = VideoIntents {
            encode: Some(encode),
            ..VideoIntents::default()
        };
        let out = comes_out(&transformed(
            episode(vec![hdr10(0)]),
            0,
            Intents::Video(set),
        ));

        assert!(out.starts_with(&format!("{codec} ")), "{out}");
        assert!(out.ends_with(" HDR10"), "{out}");
    }
}

/// An encode and a track that came in that format are the same result
#[test]
fn encoded_sound_reads_as_sound_that_came_that_way() {
    let codecs = [
        (AudioCodec::Flac, "flac"),
        (AudioCodec::Opus, "opus"),
        (AudioCodec::Aac, "aac"),
        (AudioCodec::Eac3, "eac3"),
        (AudioCodec::Ac3, "ac3"),
    ];
    for (codec, probed) in codecs {
        let made = transformed(
            episode(vec![sound("dts", 6, "en", "")]),
            0,
            encoded_audio(codec, None),
        );
        let came = episode(vec![sound(probed, 6, "eng", "")]);

        assert_eq!(shape(&made), shape(&came), "{codec}");
    }

    let mixed_down = transformed(
        episode(vec![sound("truehd", 8, "en", "")]),
        0,
        encoded_audio(AudioCodec::Aac, Some(Downmix::Stereo)),
    );
    assert_eq!(comes_out(&mixed_down), "AAC 2.0 en");
}

/// The flags, the language and the name count as they are edited, and a
/// role that only the name tells is said to be so
#[test]
fn edited_values_count_and_not_those_of_the_source() {
    let mut edited = episode(vec![
        sound("ac3", 2, "", "Commentary"),
        sound("ac3", 2, "en", "Commentary"),
        forced(pgs("de", "")),
        pgs("en", ""),
    ]);
    let tracks = &mut edited.spec.tracks;
    tracks[0].language = Some("eng".to_owned());
    *tracks[0].flag_mut(TrackFlag::Commentary) = Some(true);
    *tracks[2].flag_mut(TrackFlag::Forced) = Some(false);
    tracks[3].name = Edit::Set("Signs".to_owned());

    assert_eq!(
        comes_out(&edited),
        "AC-3 2.0 commentary en · AC-3 2.0 en (commentary by name) · PGS de · \
         PGS en (forced by name)"
    );

    edited.spec.tracks[1].name = Edit::Clear;
    assert!(comes_out(&edited).contains(" · AC-3 2.0 en · "));
}

#[test]
fn excluded_tracks_are_not_in_the_output() {
    let mut left = episode(vec![hevc(), sound("ac3", 6, "en", ""), pgs("en", "")]);
    left.spec.tracks.remove(1);
    let never_had = episode(vec![hevc(), pgs("en", "")]);

    assert_eq!(shape(&left), shape(&never_had));
}

/// The order is not what the lines are about. A season's files often have
/// theirs in another one
#[test]
fn the_same_tracks_in_another_order_are_alike() {
    let season = [
        episode(vec![
            sound("ac3", 6, "en", ""),
            pgs("en", ""),
            pgs("de", ""),
        ]),
        episode(vec![
            pgs("de", ""),
            pgs("en", ""),
            sound("ac3", 6, "en", ""),
        ]),
    ];

    assert_eq!(groups(&season).len(), 1);
}

#[test]
fn another_number_of_the_same_track_is_a_difference() {
    let with_subtitles = |count: usize| {
        let mut tracks = vec![sound("ac3", 6, "en", "")];
        tracks.extend((0..count).map(|_| pgs("en", "")));
        episode(tracks)
    };
    let season = [with_subtitles(1), with_subtitles(1), with_subtitles(3)];

    assert_eq!(
        groups(&season),
        [
            (vec![0, 1], "AC-3 5.1 en · PGS en".to_owned(), None),
            (
                vec![2],
                "AC-3 5.1 en · 3 PGS en".to_owned(),
                Some("with 2 PGS en".to_owned()),
            ),
        ]
    );
}

#[test]
fn copies_and_borrowed_tracks_come_out_too() {
    let mut with_copy =
        episode(vec![commentary(sound("dts", 6, "en", ""))]).with_copy(0, AudioCodec::Ac3);
    let probes = with_copy.context.sources.clone();
    (with_copy.spec)
        .keep_derived(TrackRef::input(0).nth_derived(1), &probes)
        .expect("a copy of the file's track");
    let both = with_copy.with_borrowed(&episode(vec![pgs("sv", "")]));

    assert_eq!(
        comes_out(&both),
        "DTS 5.1 commentary en · AC-3 5.1 commentary en · PGS sv"
    );
}

#[test]
fn a_job_that_writes_no_container_has_no_shape() {
    let mut extracts_only = episode(vec![hevc(), sound("ac3", 6, "en", "")]);
    extracts_only.spec.destination = Destination::Untouched;

    assert_eq!(shape(&extracts_only).tracks, []);
}

/// Matroska holds the timed text of an MP4 as SubRip
#[test]
fn timed_text_comes_out_as_srt() {
    let timed = with(named(subtitle(0), "mov_text", "en", ""), |common| {
        common.codec_id = Some("tx3g".to_owned());
    });
    let srt = named(subtitle(0), "subrip", "en", "");

    assert_eq!(shape(&episode(vec![timed])), shape(&episode(vec![srt])));
}

#[test]
fn no_files_make_no_groups() {
    assert_eq!(compare_shapes(&[]), []);
}
