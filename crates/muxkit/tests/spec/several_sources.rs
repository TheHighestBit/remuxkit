//! Tracks of several files written into one: the merge of two readers by
//! the time of each one's next packet, and what follows a track into a
//! file that gives it another TrackUID. The output is held to RFC 9559,
//! which wants every UID a Tag names to be one the file has

use std::io::Cursor;
use std::time::Duration;

use muxkit::ebml::{children, read_uint};
use muxkit::{Chapters, Head, MatroskaFile, Muxer, MuxerOptions, Packet, TrackEntry, TrackNumber};

use super::*;

const CHAPTER_TRACK: u32 = 0x8F;
const CHAPTER_TRACK_UID: u32 = 0x89;
const TAG_ATTACHMENT_UID: u32 = 0x63C6;
const TAG_EDITION_UID: u32 = 0x63C9;
const TARGETS: u32 = 0x63C0;
const DEFAULT_DURATION: u32 = 0x23E383;

/// A Tag of `comment` whose Targets name `targets`
fn commented(targets: &[(u32, u64)], comment: &str) -> Element {
    let targets = targets.iter().map(|(id, uid)| Element::uint(*id, *uid));

    tag(targets.collect(), &[("COMMENT", comment)])
}

/// A film: a video track of UID 101 and an audio track of UID 102, with a
/// Tag of each
fn film() -> Vec<u8> {
    let tags = Element::Master(
        TAGS,
        vec![
            commented(&[(TAG_TRACK_UID, 101)], "of the film's video"),
            commented(&[(TAG_TRACK_UID, 102)], "of the film's audio"),
        ],
    );
    let blocks = vec![
        frame(1, 0, true, b"video 0"),
        frame(2, 0, true, b"audio 0"),
        frame(2, 32, true, b"audio 32"),
        frame(1, 40, false, b"video 40"),
        frame(1, 80, false, b"video 80"),
    ];

    matroska(vec![info(None), tracks(), tags, cluster(0, blocks)])
}

/// A file of subtitles: a track whose UID is 101, as the film's video
/// track has it, and a second one of UID 202. It has a Tag of each, a Tag
/// of both, a Tag of the whole file, and chapters with a Tag of their own
fn subtitles() -> Vec<u8> {
    let entries = Element::Master(
        TRACKS,
        vec![
            entry(1, 101, 17, "S_TEXT/UTF8", Vec::new()),
            entry(2, 202, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let tags = Element::Master(
        TAGS,
        vec![
            commented(&[(TAG_TRACK_UID, 101)], "of the first subtitles"),
            commented(&[(TAG_TRACK_UID, 202)], "of the second subtitles"),
            commented(&[(TAG_TRACK_UID, 101), (TAG_TRACK_UID, 202)], "of both"),
            commented(&[], "of the subtitle file"),
            commented(&[(TAG_CHAPTER_UID, 71)], "of its chapter"),
        ],
    );
    let blocks = vec![
        frame(1, 20, true, b"a line"),
        frame(2, 20, true, b"eine Zeile"),
        frame(1, 60, true, b"another"),
    ];

    matroska(vec![
        info(None),
        entries,
        chapters(),
        tags,
        cluster(0, blocks),
    ])
}

/// The COMMENT of each Tag of `document`, with the TagTrackUIDs it names
fn track_comments(document: &Document) -> Vec<(String, Vec<u64>)> {
    let file = document.file;
    let mut found = Vec::new();
    let tags = document.first("Tags").into_iter();
    for tag in tags.flat_map(|tags| tags.all("Tag")) {
        let comment = tag.all("SimpleTag").find_map(|simple| {
            let named = simple.text_of("TagName", file).as_deref() == Some("COMMENT");
            simple.text_of("TagString", file).filter(|_| named)
        });
        let Some(comment) = comment else {
            continue;
        };
        let targets = tag.child("Targets").unwrap();
        let uids = targets.all("TagTrackUID").map(|uid| uid.uint(file));
        found.push((comment, uids.collect()));
    }

    found
}

/// What a caller does with two files of whose tracks it keeps `of_second`
/// of the second: the film's tracks first, each file's packets in the
/// order of their times, and the Tags of the second file's kept tracks
/// under the TrackUIDs the output gives those. Returns the file, and the
/// number and the UID the output gives each kept track of the second
fn merged(film: &[u8], second: &[u8], of_second: &[u64]) -> (Vec<u8>, Vec<(TrackNumber, u64)>) {
    let mut first = MatroskaFile::open(Cursor::new(film)).unwrap();
    let mut second = MatroskaFile::open(Cursor::new(second)).unwrap();
    let mut head = Head::new(MuxerOptions::new("an app 1.0"));

    let mut of_first = Vec::new();
    for entry in first.tracks().to_vec() {
        let number = entry.number().unwrap();
        of_first.push((number, head.add_track(entry).unwrap()));
    }
    head.add_tags(first.tags().unwrap());

    let mut given = Vec::new();
    let mut named = Vec::new();
    for entry in second.tracks().to_vec() {
        let (number, uid) = (entry.number().unwrap(), entry.uid().unwrap());
        if !of_second.contains(&number) {
            continue;
        }
        let track = head.add_track(entry).unwrap();
        given.push((number, track));
        named.push((uid, head.track_uid(track).unwrap()));
    }
    let source_uids: Vec<u64> = named.iter().map(|(uid, _)| *uid).collect();
    let mut tags = second.tags().unwrap().of_tracks(&source_uids).unwrap();
    for (from, to) in &named {
        tags.retarget_track(*from, *to).unwrap();
    }
    head.add_tags(&tags);
    second.read_tracks(
        &given
            .iter()
            .map(|(number, _)| *number)
            .collect::<Vec<u64>>(),
    );

    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    loop {
        let from_first = match (first.next_time().unwrap(), second.next_time().unwrap()) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => a <= b,
        };
        let (reader, numbers) = match from_first {
            true => (&mut first, &of_first),
            false => (&mut second, &given),
        };
        let (number, packet) = reader.next_packet().unwrap().unwrap();
        let (_, track) = numbers.iter().find(|(of, _)| *of == number).unwrap();
        muxer.write(*track, &packet).unwrap();
    }
    let file = muxer.finish().unwrap().output.into_inner();
    let uids = given.iter().zip(&named);

    (
        file,
        uids.map(|((_, track), (_, uid))| (*track, *uid)).collect(),
    )
}

#[test]
fn the_files_these_merges_start_from_are_valid() {
    valid(&film());
    valid(&subtitles());
}

/// Two readers, each asked for the time of its next packet, give a caller
/// the packets of both files in the order of their times, where each file
/// has its own in that order. The file the muxer writes of them holds each
/// track's frames at the times they had, and no block lies before the one
/// written ahead of it
#[test]
fn two_files_merged_by_their_next_times_give_one_file_in_time_order() {
    let (file, given) = merged(&film(), &subtitles(), &[1, 2]);
    let document = valid(&file);
    let blocks = document.blocks();

    let times: Vec<i64> = blocks.iter().map(|block| block.time).collect();
    let mut in_order = times.clone();
    in_order.sort();
    assert_eq!(times, in_order);

    let frames = |track: u64| -> Vec<(i64, Vec<u8>)> {
        let of = decoded(&blocks, track).into_iter();
        of.map(|(time, _, frame)| (time, frame)).collect()
    };
    let lines = |lines: &[(i64, &[u8])]| -> Vec<(i64, Vec<u8>)> {
        (lines.iter().map(|(time, line)| (*time, line.to_vec()))).collect()
    };
    // the output counts in milliseconds, as a file with a video track does
    assert_eq!(
        frames(1),
        lines(&[(0, b"video 0"), (40, b"video 40"), (80, b"video 80")])
    );
    assert_eq!(frames(2), lines(&[(0, b"audio 0"), (32, b"audio 32")]));
    assert_eq!(
        frames(given[0].0.get()),
        lines(&[(20, b"a line"), (60, b"another")])
    );
    assert_eq!(frames(given[1].0.get()), lines(&[(20, b"eine Zeile")]));
}

/// RFC 9559 5.1.4.1.2: a TrackUID identifies one track of the Segment, so
/// the second file's track of UID 101 gets another in a file that has the
/// film's. 5.1.8.1.1.3: a TagTrackUID "MUST match the TrackUID value of a
/// track found in this Segment", so its Tags name it by the new one, and
/// the film's video track keeps its own Tag
#[test]
fn the_tags_of_a_track_follow_it_to_the_uid_the_output_gives_it() {
    let (file, given) = merged(&film(), &subtitles(), &[1, 2]);
    let document = valid(&file);
    let (first, second) = (given[0].1, given[1].1);
    assert_ne!(first, 101);
    assert_eq!(second, 202);

    let of = |comment: &str, uids: &[u64]| (comment.to_owned(), uids.to_vec());
    assert_eq!(
        track_comments(&document),
        [
            of("of the film's video", &[101]),
            of("of the film's audio", &[102]),
            of("of the first subtitles", &[first]),
            of("of the second subtitles", &[202]),
            of("of both", &[first, 202]),
        ]
    );
}

/// A Tag's targets are of four kinds, each with UIDs of its own kind (RFC
/// 9559 5.1.8.1.1.3 to 5.1.8.1.1.6): a chapter, an edition or an
/// attachment may have the number a track has. A track's new UID changes
/// the TagTrackUID that names it, and no other target
#[test]
fn a_tracks_new_uid_leaves_the_other_targets_of_its_number() {
    use muxkit::ebml::{children, read_uint};

    let of_one_number = commented(
        &[
            (TAG_TRACK_UID, 101),
            (TAG_CHAPTER_UID, 101),
            (TAG_EDITION_UID, 101),
            (TAG_ATTACHMENT_UID, 101),
            (TAG_TRACK_UID, 102),
        ],
        "of one number",
    );
    let mut tags = muxkit::Tags::from_source(&of_one_number.bytes()).unwrap();
    tags.retarget_track(101, 7).unwrap();

    let tag = &children(tags.data()).unwrap()[0];
    let fields = children(tag.data).unwrap();
    let targets = fields.iter().find(|f| f.header.id == TARGETS).unwrap();
    let named: Vec<(u32, u64)> = (children(targets.data).unwrap().iter())
        .map(|target| (target.header.id, read_uint(target.data).unwrap()))
        .collect();
    assert_eq!(
        named,
        [
            (TAG_TRACK_UID, 7),
            (TAG_CHAPTER_UID, 101),
            (TAG_EDITION_UID, 101),
            (TAG_ATTACHMENT_UID, 101),
            (TAG_TRACK_UID, 102),
        ]
    );
}

/// Which Tags go with a track into another file. RFC 9559 5.1.8.1.1.3 to
/// 5.1.8.1.1.6: a target's UID is one of the Segment the Tag is in, and 0
/// stands for all of them. So:
///
/// - a Tag of the track goes with it, without the UIDs of tracks that stay
///   behind, which the other file does not have;
/// - a Tag without a target describes its own file, and stays behind. So
///   does one of TagTrackUID 0, which is for every track of its file;
/// - a Tag that names an edition, a chapter or an attachment stays with
///   those.
///
/// That the Tag of the whole file stays behind is a choice, as mkvmerge
/// has it for the files it only takes tracks of
#[test]
fn the_tags_that_go_with_a_track_are_those_that_name_it() {
    let all = Element::Master(
        TAGS,
        vec![
            commented(&[(TAG_TRACK_UID, 202)], "of the track"),
            commented(&[(TAG_TRACK_UID, 101), (TAG_TRACK_UID, 202)], "of two"),
            commented(&[(TAG_TRACK_UID, 101)], "of another track"),
            commented(&[(TAG_TRACK_UID, 0)], "of every track"),
            commented(
                &[(TAG_TRACK_UID, 0), (TAG_TRACK_UID, 202)],
                "of all and one",
            ),
            commented(&[], "of the file"),
            commented(
                &[(TAG_TRACK_UID, 202), (TAG_CHAPTER_UID, 71)],
                "in a chapter",
            ),
            commented(
                &[(TAG_TRACK_UID, 202), (TAG_EDITION_UID, 5)],
                "in an edition",
            ),
            commented(
                &[(TAG_TRACK_UID, 202), (TAG_ATTACHMENT_UID, 61)],
                "with a font",
            ),
        ],
    );
    let source = matroska(vec![
        info(None),
        Element::Master(TRACKS, vec![entry(1, 202, 17, "S_TEXT/UTF8", Vec::new())]),
        all,
        cluster(0, vec![frame(1, 0, true, b"a line")]),
    ]);

    let (file, _) = merged(&film(), &source, &[1]);
    let document = valid(&file);
    let of_the_track: Vec<(String, Vec<u64>)> = track_comments(&document)
        .into_iter()
        .filter(|(comment, _)| !comment.starts_with("of the film"))
        .collect();
    let of = |comment: &str| (comment.to_owned(), vec![202]);
    assert_eq!(
        of_the_track,
        [of("of the track"), of("of two"), of("of all and one")]
    );
}

/// "The CRC-32 Element value MUST be subsequently updated to reflect the
/// changed data" (RFC 8794 14.2): a Tag and its Targets that each start
/// with a CRC-32 have it counted again once a TagTrackUID in them changes.
/// The oracle holds each CRC-32 to its data
#[test]
fn a_tag_whose_target_changes_keeps_its_crc_32s_true() {
    let checked_tag = |uid: u64, comment: &str| {
        let targets = Element::Checked(TARGETS, vec![Element::uint(TAG_TRACK_UID, uid)]);
        let Element::Master(id, mut fields) = tag(Vec::new(), &[("COMMENT", comment)]) else {
            unreachable!("a Tag is a master");
        };
        fields[0] = targets;
        Element::Checked(id, fields)
    };
    let all = Element::Master(
        TAGS,
        vec![
            checked_tag(101, "of the subtitles"),
            checked_tag(202, "of other subtitles"),
        ],
    );
    let entries = vec![
        entry(1, 101, 17, "S_TEXT/UTF8", Vec::new()),
        entry(2, 202, 17, "S_TEXT/UTF8", Vec::new()),
    ];
    let source = matroska(vec![
        info(None),
        Element::Master(TRACKS, entries),
        all,
        cluster(0, vec![frame(1, 0, true, b"a line")]),
    ]);
    valid(&source);

    let (file, given) = merged(&film(), &source, &[1, 2]);
    let document = valid(&file);
    assert_ne!(given[0].1, 101);
    let found = track_comments(&document);
    let of = |comment: &str, uid: u64| (comment.to_owned(), vec![uid]);
    assert!(found.contains(&of("of the subtitles", given[0].1)));
    assert!(found.contains(&of("of other subtitles", 202)));

    // each Tag still starts with a CRC-32, and so do its Targets
    let tags = document.first("Tags").unwrap();
    let of_subtitles = tags.all("Tag").filter(|tag| {
        let uids = tag.child("Targets").unwrap().all("TagTrackUID");
        uids.map(|uid| uid.uint(&file))
            .any(|uid| uid != 101 && uid != 102)
    });
    let mut checked = 0;
    for tag in of_subtitles {
        assert!(tag.child("CRC-32").is_some());
        assert!(tag.child("Targets").unwrap().child("CRC-32").is_some());
        checked += 1;
    }
    assert_eq!(checked, 2);
}

/// A ChapterTrack lists the tracks its chapter is for, by their UIDs. RFC
/// 9559 does not have the element, which older files do, so this test
/// reads it with the crate's own EBML reader. A track whose TrackUID the
/// output changes is named by the new one in each ChapterTrack, and every
/// other UID stays. The masters around it start with a CRC-32, which the
/// oracle holds to the changed data (RFC 8794 14.2)
#[test]
fn a_chapter_track_follows_a_track_to_the_uid_the_output_gives_it() {
    let atom = |uid: u64, of_tracks: &[u64]| {
        let uids = (of_tracks.iter()).map(|uid| Element::uint(CHAPTER_TRACK_UID, *uid));
        Element::Checked(
            CHAPTER_ATOM,
            vec![
                Element::uint(CHAPTER_UID, uid),
                Element::uint(CHAPTER_TIME_START, 0),
                Element::Master(CHAPTER_TRACK, uids.collect()),
            ],
        )
    };
    let edition = Element::Checked(EDITION_ENTRY, vec![atom(71, &[101, 102]), atom(72, &[102])]);
    let stored = Element::Checked(CHAPTERS, vec![edition]);
    let mut chapters = Chapters::from_source(&stored.data()).unwrap();
    chapters.retarget_track(102, 7).unwrap();

    let source = film();
    let reader = MatroskaFile::open(Cursor::new(&source[..])).unwrap();
    let mut head = Head::new(MuxerOptions::new("an app 1.0"));
    let video = head.add_track(reader.tracks()[0].clone()).unwrap();
    head.set_chapters(chapters);
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let mut keyframe = Packet::new(Duration::ZERO, b"video");
    keyframe.keyframe = true;
    muxer.write(video, &keyframe).unwrap();
    let file = muxer.finish().unwrap().output.into_inner();

    let document = Document::read(&file);
    let unknown = |violation: &&String| !violation.contains("an element 0x8F");
    let others: Vec<&String> = document.violations.iter().filter(unknown).collect();
    assert_eq!(others, Vec::<&String>::new());

    let written = document.first("Chapters").unwrap().bytes(&file);
    let of = |data, id: u32| -> Vec<muxkit::ebml::Child<'_>> {
        let found = children(data).unwrap().into_iter();
        found.filter(|child| child.header.id == id).collect()
    };
    let mut listed = Vec::new();
    for edition in of(written, EDITION_ENTRY) {
        for atom in of(edition.data, CHAPTER_ATOM) {
            for track in of(atom.data, CHAPTER_TRACK) {
                let uids = of(track.data, CHAPTER_TRACK_UID);
                let uids = uids.iter().map(|uid| read_uint(uid.data).unwrap());
                listed.push(uids.collect::<Vec<u64>>());
            }
        }
    }
    assert_eq!(listed, [vec![101, 7], vec![7]]);
}

/// RFC 9559 5.1.4.1.12: an entry has one DefaultDuration at the most, and
/// it is not 0. One that is set takes the place of the entry's own, a
/// duration of 0 leaves the entry without one, and so does none
#[test]
fn a_default_duration_is_set_once_and_is_never_0() {
    let stored = entry(
        1,
        101,
        1,
        "V_MPEG4/ISO/AVC",
        vec![Element::uint(DEFAULT_DURATION, 40_000_000)],
    );
    let written = |duration: Option<Duration>| {
        let mut entry = TrackEntry::from_source(&stored.data()).unwrap();
        assert_eq!(entry.default_duration(), Some(Duration::from_millis(40)));
        entry.set_default_duration(duration);

        let mut head = Head::new(MuxerOptions::new("an app 1.0"));
        let video = head.add_track(entry).unwrap();
        let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
        let mut keyframe = Packet::new(Duration::ZERO, b"video");
        keyframe.keyframe = true;
        muxer.write(video, &keyframe).unwrap();
        muxer.finish().unwrap().output.into_inner()
    };
    let durations = |file: &[u8]| -> Vec<u64> {
        let document = valid(file);
        let tracks = document.first("Tracks").unwrap();
        let entry = tracks.child("TrackEntry").unwrap();
        (entry.all("DefaultDuration").map(|d| d.uint(file))).collect()
    };

    let stretched = Duration::from_nanos(41_708_333);
    assert_eq!(durations(&written(Some(stretched))), [41_708_333]);
    assert_eq!(durations(&written(Some(Duration::ZERO))), Vec::<u64>::new());
    assert_eq!(durations(&written(None)), Vec::<u64>::new());
}

/// What a file says of one track alone: the SimpleTags of each Tag whose
/// only target is the track's UID (RFC 9559 5.1.8.1.1.3). A Tag of two
/// tracks, of every track or of the whole file says nothing of the one.
/// The statistics the muxer writes of a track are read back this way
#[test]
fn the_simple_tags_of_one_track_are_those_of_the_tags_that_name_it_alone() {
    let all = Element::Master(
        TAGS,
        vec![
            commented(&[(TAG_TRACK_UID, 202)], "of the track"),
            commented(&[(TAG_TRACK_UID, 101), (TAG_TRACK_UID, 202)], "of two"),
            commented(&[(TAG_TRACK_UID, 0)], "of every track"),
            commented(&[], "of the file"),
            commented(
                &[(TAG_TRACK_UID, 202), (TAG_CHAPTER_UID, 71)],
                "in a chapter",
            ),
        ],
    );
    let tags = muxkit::Tags::from_source(&all.data()).unwrap();
    let pair = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    assert_eq!(
        tags.simple_tags_of_track(202),
        [pair("COMMENT", "of the track")]
    );
    assert_eq!(tags.simple_tags_of_track(303), []);

    let (file, given) = merged(&film(), &subtitles(), &[1, 2]);
    let written = MatroskaFile::open(Cursor::new(&file[..])).unwrap();
    let of_second = written.tags().unwrap().simple_tags_of_track(given[1].1);
    assert!(of_second.contains(&pair("COMMENT", "of the second subtitles")));
    assert!(of_second.contains(&pair("NUMBER_OF_FRAMES", "1")));
}
