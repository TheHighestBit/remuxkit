//! What the output takes of the head of ffmpeg's stream of a file: its
//! chapters and its tags of tracks, read by the job's own reads of the
//! file, and nothing of a file no read of which is asked for

use std::path::{Path, PathBuf};

use muxkit::id;
use muxkit::testing::tag;

use super::piped_tests::{ac3_frames, piped_job, piped_track};
use super::tests::{film, info, kept, output, run, text};
use super::{Mux, MuxedTrack, Source};
use crate::spec::TrackSync;
use crate::testing::{Element, cluster, matroska, simple_block, track_entry};

/// A Matroska file of two tracks of AC-3, numbered 1 and 2 with the UIDs
/// 101 and 102. It has a chapter from 0 to 0.5 s, and a COMMENT of each
/// track: `of the first` and `of the second`
fn two_track_film(dir: &Path) -> PathBuf {
    let sound = || {
        let rate = Element::Data(id::SAMPLING_FREQUENCY, 48_000f64.to_be_bytes().to_vec());
        Element::Master(id::AUDIO, vec![rate, Element::uint(id::CHANNELS, 2)])
    };
    let entry = |number, uid| {
        let fields = vec![
            Element::uint(id::TRACK_TYPE, 2),
            text(id::CODEC_ID, "A_AC3"),
            sound(),
        ];
        track_entry(number, uid, fields)
    };
    let chapter = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(id::CHAPTER_UID, 71),
            Element::uint(id::CHAPTER_TIME_START, 0),
            Element::uint(id::CHAPTER_TIME_END, 500_000_000),
        ],
    );
    let of = |uid: u64, comment: &str| {
        tag(
            vec![Element::uint(id::TAG_TRACK_UID, uid)],
            &[("COMMENT", comment)],
        )
    };
    // a frame of each track each 32 ms
    let frames = ac3_frames(dir);
    let blocks = (frames.iter().enumerate()).flat_map(|(n, frame)| {
        let at = (n * 32) as i16;
        [simple_block(1, at, frame), simple_block(2, at, frame)]
    });
    let segment = vec![
        info(None),
        Element::Master(id::TRACKS, vec![entry(1, 101), entry(2, 102)]),
        Element::Master(
            id::CHAPTERS,
            vec![Element::Master(id::EDITION_ENTRY, vec![chapter])],
        ),
        Element::Master(
            id::TAGS,
            vec![of(101, "of the first"), of(102, "of the second")],
        ),
        cluster(0, blocks.collect()),
    ];
    let path = dir.join("film.mkv");
    std::fs::write(&path, matroska(segment)).unwrap();

    path
}

/// The COMMENT the output's tags give the track of TrackUID `uid`
fn comment_of_track(job: &Mux, uid: u64) -> Vec<String> {
    let file = output(job);
    let tags = file.tags().map(|tags| tags.simple_tags_of_track(uid));
    let comments = tags.unwrap_or_default().into_iter();

    comments
        .filter(|(name, _)| name == "COMMENT")
        .map(|(_, value)| value)
        .collect()
}

/// An input that ffmpeg reads gives the output its chapters, from the head
/// of ffmpeg's stream
#[test]
fn a_piped_input_gives_the_output_its_chapters() {
    let dir = tempfile::tempdir().unwrap();
    let job = piped_job(two_track_film(dir.path()), 0, &[0]);

    run(&job).unwrap();

    let file = output(&job);
    let chapters = file.chapters().expect("the input's chapter");
    let editions = muxkit::ebml::children(chapters.data()).unwrap();
    let edition = editions
        .iter()
        .find(|field| field.header.id == id::EDITION_ENTRY);
    let in_edition = muxkit::ebml::children(edition.unwrap().data).unwrap();
    assert!(
        in_edition
            .iter()
            .any(|field| field.header.id == id::CHAPTER_ATOM)
    );
}

/// A synced track that a read of its own takes has the tags ffmpeg's
/// stream of that read gives it. They name it by the UID the output gives
/// it, as the tags of the input's other track do
#[test]
fn a_piped_track_read_by_itself_keeps_its_tags_under_the_outputs_uid() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = piped_job(two_track_film(dir.path()), 0, &[0, 1]);
    job.tracks[1].sync = Some(TrackSync {
        shift_ms: 100,
        stretch: None,
    });
    job.tracks[1].alone = true;

    run(&job).unwrap();

    assert_eq!(comment_of_track(&job, 500), ["of the first"]);
    assert_eq!(comment_of_track(&job, 501), ["of the second"]);
}

/// A track of an extra that ffmpeg reads has the tags ffmpeg's stream
/// gives it, under the UID the output gives it
#[test]
fn a_track_of_a_piped_extra_keeps_its_tags_under_the_outputs_uid() {
    let dir = tempfile::tempdir().unwrap();
    let path = two_track_film(dir.path());
    let mut job = piped_job(path.clone(), 0, &[]);
    // the same file as the input, read by the Matroska reader
    job.sources.insert(0, Source::Matroska(path));
    job.tracks = vec![
        kept(1, 101),
        MuxedTrack {
            source: 1,
            ..piped_track(1, 1)
        },
    ];

    run(&job).unwrap();

    assert_eq!(comment_of_track(&job, 101), ["of the first"]);
    assert_eq!(comment_of_track(&job, 501), ["of the second"]);
}

/// The input gives the output its title, its chapters and its tags. An
/// input that ffmpeg reads gives them with its kept tracks, and none
/// without one. No ffmpeg reads it then, and ffmpeg could not read this
/// one
#[test]
fn a_piped_input_without_a_kept_track_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let unreadable = dir.path().join("in.ts");
    std::fs::write(&unreadable, vec![0x55; 4000]).unwrap();
    let extra = dir.path().join("extra.mkv");
    std::fs::write(&extra, film(Vec::new())).unwrap();
    let mut job = piped_job(unreadable, 0, &[]);
    job.sources.push(Source::Matroska(extra));
    job.tracks = vec![MuxedTrack {
        source: 1,
        ..kept(2, 102)
    }];

    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let file = output(&job);
    assert_eq!(file.tracks().len(), 1);
    assert_eq!(file.info().title, None);
    assert!(file.chapters().is_none());
}
