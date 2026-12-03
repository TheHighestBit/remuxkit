//! What the mux step decides of several files and of a sync: which reader
//! gives which track, the order the packets of several readers go out in,
//! what follows a track into the output, where a sync puts a track, and
//! what the file of a synced track's extraction holds

use std::fs::File;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use muxkit::testing::{tag, with_a_cue_point_astray};
use muxkit::{MatroskaFile, id};

use super::tests::{
    comments, entry, film, info, job, kept, long_film, long_film_with_its_line_in, output, run,
    text,
};
use super::{Mux, MuxError, MuxedTrack, Source, mux};
use crate::probe::Rational;
use crate::spec::TrackSync;
use crate::testing::{self, Element, block_group, cluster, matroska, simple_block};

const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;
const CHAPTER_TRACK: u32 = 0x8F;
const CHAPTER_TRACK_UID: u32 = 0x89;
const BLOCK_DURATION: u32 = 0x9B;

fn commented(target: u32, uid: u64, comment: &str) -> Element {
    tag(vec![Element::uint(target, uid)], &[("COMMENT", comment)])
}

/// A file of two dubs, audio tracks numbered 1 and 2 with the UIDs
/// `first_uid` and 202. It has a title, a chapter and an attachment of its
/// own, a tag of each track, a tag of its chapter and a tag of the whole
/// file
fn dubs(first_uid: u64) -> Vec<u8> {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, first_uid, 2, "A_AC3", Vec::new()),
            entry(2, 202, 2, "A_AC3", Vec::new()),
        ],
    );
    let chapter = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 81),
            Element::uint(CHAPTER_TIME_START, 0),
        ],
    );
    let chapters = Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, vec![chapter])],
    );
    let font = Element::Master(
        id::ATTACHED_FILE,
        vec![
            text(id::FILE_NAME, "dub.ttf"),
            text(id::FILE_MEDIA_TYPE, "font/ttf"),
            Element::uint(id::FILE_UID, 91),
            Element::Data(id::FILE_DATA, b"a font".to_vec()),
        ],
    );
    let tags = Element::Master(
        id::TAGS,
        vec![
            commented(id::TAG_TRACK_UID, first_uid, "of the dub"),
            commented(id::TAG_TRACK_UID, 202, "of the other dub"),
            commented(id::TAG_CHAPTER_UID, 81, "of the dubs' chapter"),
            tag(Vec::new(), &[("COMMENT", "of the dub file")]),
        ],
    );
    let blocks = vec![
        simple_block(1, 5, b"dub 5"),
        simple_block(2, 5, b"other 5"),
        simple_block(1, 20, b"dub 20"),
        simple_block(1, 60, b"dub 60"),
    ];

    matroska(vec![
        info(Some("Dubs")),
        tracks,
        Element::Master(id::ATTACHMENTS, vec![font]),
        chapters,
        tags,
        cluster(0, blocks),
    ])
}

/// Track `number` of the first extra, which has `uid` there and keeps it
fn of_extra(number: u64, uid: u64) -> MuxedTrack {
    MuxedTrack {
        source: 1,
        label: format!("A{}", number - 1),
        ..kept(number, uid)
    }
}

fn synced(track: MuxedTrack, shift_ms: i64, stretch: Option<(i64, i64)>) -> MuxedTrack {
    MuxedTrack {
        sync: Some(TrackSync {
            shift_ms,
            stretch: stretch.map(|(num, den)| Rational { num, den }),
        }),
        // as the plan has it: a stretched track is read by itself
        alone: stretch.is_some(),
        ..track
    }
}

/// The mux of `input` and of `extra`, written as `extra.mka` in `dir`. It
/// keeps the input's three tracks until a test says otherwise
fn job_with_extra(dir: &Path, input: &[u8], extra: &[u8]) -> Mux {
    let mut job = job(dir, input);
    let path = dir.join("extra.mka");
    std::fs::write(&path, extra).unwrap();
    job.sources.push(Source::Matroska(path));

    job
}

/// A packet of the output: its track's number there, its time in
/// milliseconds and its frame
type WrittenPacket = (u64, u128, Vec<u8>);

/// Each packet of the output in the order the file has them
fn packets(job: &Mux) -> Vec<WrittenPacket> {
    let mut reader = output(job);
    let mut packets = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        let frame = packet.frames.iter().next().unwrap().to_vec();
        packets.push((number, packet.time.as_millis(), frame));
    }

    packets
}

fn packet(number: u64, millis: u128, frame: &[u8]) -> WrittenPacket {
    (number, millis, frame.to_vec())
}

/// The COMMENT of each tag of the output that names tracks, with the
/// TagTrackUIDs it names
fn track_comments(job: &Mux) -> Vec<(String, Vec<u64>)> {
    use muxkit::ebml::{children, read_uint};

    let reader = output(job);
    let tags = reader.tags().map(|tags| tags.data().to_vec());
    let mut found = Vec::new();
    for tag in children(&tags.unwrap_or_default()).unwrap() {
        let fields = children(tag.data).unwrap();
        let mut uids = Vec::new();
        let mut comment = None;
        for field in &fields {
            let inside = children(field.data).unwrap_or_default();
            let of = |id| inside.iter().find(|child| child.header.id == id);
            if field.header.id == id::TARGETS {
                let named = inside.iter().filter(|t| t.header.id == id::TAG_TRACK_UID);
                uids.extend(named.map(|uid| read_uint(uid.data).unwrap()));
            } else if of(id::TAG_NAME).is_some_and(|name| name.data == b"COMMENT") {
                comment = of(id::TAG_STRING).map(|v| String::from_utf8_lossy(v.data).into_owned());
            }
        }
        if let (Some(comment), false) = (comment, uids.is_empty()) {
            found.push((comment, uids));
        }
    }

    found
}

/// The packets of several files go out in the order of their times, each
/// file's own in the order the file has them. Where two files have a
/// packet at one time, the input's goes first. mkvmerge writes the
/// earliest packet over all its files too
/// (`src/merge/output_control.cpp:2198-2212`)
#[test]
fn the_packets_of_two_files_go_out_in_the_order_of_their_times() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &dubs(201));
    job.tracks = vec![kept(1, 101), of_extra(1, 201), kept(2, 102)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"video"),
            packet(3, 0, b"audio"),
            packet(2, 5, b"dub 5"),
            packet(2, 20, b"dub 20"),
            packet(1, 40, b"more video"),
            packet(2, 60, b"dub 60"),
        ]
    );
    let uids: Vec<Option<u64>> = (output(&job).tracks().iter())
        .map(|entry| entry.uid())
        .collect();
    assert_eq!(uids, [Some(101), Some(201), Some(102)]);
}

/// An extra gives its kept tracks, and the tags that name them. Its title,
/// its chapters, its attachments, the tags of those and the tag of the
/// whole file stay behind, as mkvmerge leaves them when it is asked for a
/// file's tracks alone
#[test]
fn an_extra_gives_its_tracks_and_their_tags_and_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let input = film(Vec::new());
    let mut job = job_with_extra(dir.path(), &input, &dubs(201));
    job.tracks.push(of_extra(1, 201));
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let written = output(&job);
    assert_eq!(written.info().title.as_deref(), Some("A film"));
    let of_input = MatroskaFile::open(File::open(job.input()).unwrap()).unwrap();
    assert_eq!(written.chapters(), of_input.chapters());
    assert_eq!(written.attachments(), []);
    assert_eq!(
        comments(&job),
        ["of the audio", "of the chapter", "of the dub"]
    );
}

/// An input of which no track is kept still gives the output its title,
/// its chapters and its attachments
#[test]
fn an_input_without_a_kept_track_still_gives_what_else_it_holds() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &dubs(201));
    job.tracks = vec![of_extra(2, 202)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let written = output(&job);
    assert_eq!(written.info().title.as_deref(), Some("A film"));
    assert!(written.chapters().is_some());
    assert_eq!(packets(&job), [packet(1, 5, b"other 5")]);
    assert_eq!(comments(&job), ["of the chapter", "of the other dub"]);
}

/// A TrackUID is one track's (RFC 9559, 5.1.4.1.2), so of two tracks with
/// one UID the later in the output gets the UID the plan drew. A
/// TagTrackUID "MUST match the TrackUID value of a track found in this
/// Segment" (5.1.8.1.1.3): the tags of that track's file name it by the
/// drawn UID, and the tags of the other file still name the other track
#[test]
fn a_track_whose_uid_another_files_track_has_takes_its_tags_to_the_drawn_one() {
    let drawn = 0x0D0D_0D0D;
    let of = |comment: &str, uid: u64| (comment.to_owned(), vec![uid]);

    // the extra's first dub has the UID of the input's audio track
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &dubs(102));
    job.tracks.push(MuxedTrack {
        uid: drawn,
        ..of_extra(1, 102)
    });
    run(&job).unwrap();
    assert_eq!(
        track_comments(&job),
        [of("of the audio", 102), of("of the dub", drawn)]
    );

    // the dub comes first and keeps the UID, and the input's track gets
    // the drawn one
    job.tracks = vec![
        of_extra(1, 102),
        MuxedTrack {
            uid: drawn,
            ..kept(2, 102)
        },
    ];
    run(&job).unwrap();
    assert_eq!(
        track_comments(&job),
        [of("of the audio", drawn), of("of the dub", 102)]
    );
    let uids: Vec<Option<u64>> = (output(&job).tracks().iter())
        .map(|entry| entry.uid())
        .collect();
    assert_eq!(uids, [Some(102), Some(drawn)]);
}

/// A ChapterTrack of the input lists the tracks its chapter is for. One
/// whose track the output has under a drawn UID names it by that one
#[test]
fn the_inputs_chapters_name_a_track_by_the_uid_the_output_gives_it() {
    use muxkit::ebml::{children, read_uint};

    let chapter = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
            Element::Master(
                CHAPTER_TRACK,
                vec![
                    Element::uint(CHAPTER_TRACK_UID, 101),
                    Element::uint(CHAPTER_TRACK_UID, 102),
                ],
            ),
        ],
    );
    let input = matroska(vec![
        info(None),
        Element::Master(
            id::TRACKS,
            vec![
                entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
                entry(2, 102, 2, "A_AC3", Vec::new()),
            ],
        ),
        Element::Master(
            id::CHAPTERS,
            vec![Element::Master(id::EDITION_ENTRY, vec![chapter])],
        ),
        cluster(0, vec![simple_block(1, 0, b"video")]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &input, &dubs(102));
    job.tracks = vec![
        kept(1, 101),
        of_extra(1, 102),
        MuxedTrack {
            uid: 0x0D0D,
            ..kept(2, 102)
        },
    ];
    run(&job).unwrap();

    let written = output(&job);
    let editions = children(written.chapters().unwrap().data()).unwrap();
    let atoms = children(editions[0].data).unwrap();
    let fields = children(atoms[0].data).unwrap();
    let listed = fields
        .iter()
        .find(|f| f.header.id == CHAPTER_TRACK)
        .unwrap();
    let uids: Vec<u64> = (children(listed.data).unwrap().iter())
        .map(|uid| read_uint(uid.data).unwrap())
        .collect();
    assert_eq!(uids, [101, 0x0D0D]);
}

/// A TrackOperation names the tracks it joins by their TrackUIDs (RFC 9559,
/// 5.1.4.1.30.6). One that names a track the output has under another UID
/// would name no track there, or another's, so it goes, as one that names
/// a dropped track does
#[test]
fn a_track_operation_names_no_track_the_output_has_under_another_uid() {
    const TRACK_OPERATION: u32 = 0xE2;
    const TRACK_JOIN_BLOCKS: u32 = 0xE9;
    const TRACK_JOIN_UID: u32 = 0xED;

    let joined = |uids: &[u64]| {
        let uids = uids.iter().map(|uid| Element::uint(TRACK_JOIN_UID, *uid));
        let join = Element::Master(TRACK_JOIN_BLOCKS, uids.collect());
        vec![Element::Master(TRACK_OPERATION, vec![join])]
    };
    let input = matroska(vec![
        info(None),
        Element::Master(
            id::TRACKS,
            vec![
                entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
                entry(2, 102, 1, "V_MPEG4/ISO/AVC", Vec::new()),
                entry(3, 103, 1, "V_MPEG4/ISO/AVC", joined(&[101, 102])),
            ],
        ),
        cluster(0, vec![simple_block(1, 0, b"video")]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &input, &dubs(102));
    let joined_uids = |job: &Mux| -> Vec<u64> {
        use muxkit::ebml::{children, read_uint};

        run(job).unwrap();
        let written = output(job);
        let entry = written.tracks().iter().find(|e| e.uid() == Some(103));
        let Some(operation) = entry.unwrap().child(TRACK_OPERATION) else {
            return Vec::new();
        };
        let join = children(operation).unwrap();
        let uids = children(join[0].data).unwrap();
        uids.iter()
            .map(|uid| read_uint(uid.data).unwrap())
            .collect()
    };

    assert_eq!(joined_uids(&job), [101, 102]);
    // the extra's dub comes first and keeps the UID 102, so the input's
    // second track has a drawn one, and the operation that names 102 goes
    job.tracks = vec![
        of_extra(1, 102),
        kept(1, 101),
        MuxedTrack {
            uid: 0x0D0D,
            ..kept(2, 102)
        },
        kept(3, 103),
    ];
    assert_eq!(joined_uids(&job), [0u64; 0]);
}

/// A sync moves its track's times, and the track's packets go out where
/// the new times put them among the others. The file has the subtitle
/// line between the first frames, and with 35 ms more it lies behind the
/// second video frame. mkvmerge places a synced track by its new times
/// too (`src/merge/generic_packetizer.cpp:1476-1494`)
#[test]
fn a_synced_track_goes_out_where_its_new_times_put_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    job.tracks[2] = synced(kept(3, 103), 35, None);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"video"),
            packet(2, 0, b"audio"),
            packet(1, 40, b"more video"),
            packet(3, 45, b"a line"),
        ]
    );

    // at one time with packets of the tracks that keep their times, it
    // goes out after them
    job.tracks[2] = synced(kept(3, 103), -10, None);
    run(&job).unwrap();
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"video"),
            packet(2, 0, b"audio"),
            packet(3, 0, b"a line"),
            packet(1, 40, b"more video"),
        ]
    );
}

/// What a sync moves before the file's start is left out, frame by frame,
/// as mkvmerge leaves it out. The track stays, with the frames from 0 on
#[test]
fn a_frame_that_a_sync_moves_before_0_is_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(Vec::new()));
    job.tracks[0] = synced(kept(1, 101), -30, None);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(output(&job).tracks().len(), 3);
    assert_eq!(
        packets(&job),
        [
            packet(2, 0, b"audio"),
            packet(3, 10, b"a line"),
            packet(1, 10, b"more video"),
        ]
    );
}

/// A file of one subtitle track, whose entry says a frame lasts 40 ms, with
/// a line at 1 s that lasts 2 s and a line at 4 s that states no length
fn stretched_source() -> Vec<u8> {
    let lasting = vec![Element::uint(BLOCK_DURATION, 2000)];
    let tracks = Element::Master(
        id::TRACKS,
        vec![entry(
            1,
            101,
            17,
            "S_TEXT/UTF8",
            vec![Element::uint(id::DEFAULT_DURATION, 40_000_000)],
        )],
    );

    matroska(vec![
        info(None),
        tracks,
        cluster(
            0,
            vec![
                block_group(1, 1000, b"a line", lasting),
                simple_block(1, 4000, b"another"),
            ],
        ),
    ])
}

/// A stretch multiplies each time and each length, and the shift then
/// moves the time: 25/23.976 fits the subtitles of a 25 fps release to a
/// 23.976 fps picture. What a frame lasts by its entry is stretched too,
/// so a block that states no length still lasts what its entry says
#[test]
fn a_stretch_lengthens_the_times_the_lengths_and_the_default_duration() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &stretched_source());
    job.tracks = vec![synced(kept(1, 101), -100, Some((25_000, 23_976)))];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let mut reader = output(&job);
    // 40 ms * 25000/23976, cut to a whole nanosecond
    let default = reader.tracks()[0].default_duration();
    assert_eq!(default, Some(Duration::from_nanos(41_708_375)));
    let mut lines = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        lines.push((packet.time, packet.duration));
    }
    // 1 s lands at 942.709 ms and its end at 3028.128 ms, each on the
    // tick nearest to it. 4 s lands at 4070.837 ms
    let ms = Duration::from_millis;
    assert_eq!(lines[0], (ms(943), Some(ms(2085))));
    assert_eq!(lines[1].0, ms(4071));
}

/// The file of a synced track's extraction is written from the packets
/// the output gets, so its times are the output's: each line starts and
/// ends on the tick the output's block does
#[test]
fn the_file_of_a_synced_tracks_extraction_holds_the_outputs_times() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &stretched_source());
    let file = dir.path().join("lines.srt");
    job.tracks = vec![MuxedTrack {
        tap: Some(file.clone()),
        ..synced(kept(1, 101), -100, Some((25_000, 23_976)))
    }];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let clock = |time: Duration| {
        let millis = time.as_millis();
        let (seconds, millis) = (millis / 1000, millis % 1000);
        format!("00:00:{seconds:02},{millis:03}")
    };
    let mut reader = output(&job);
    let mut expected = Vec::new();
    while let Some((_, packet)) = reader.next_packet().unwrap() {
        let end = packet.time + packet.duration.unwrap();
        expected.push(format!("{} --> {}", clock(packet.time), clock(end)));
    }
    assert_eq!(expected[0], "00:00:00,943 --> 00:00:03,028");

    let written = std::fs::read_to_string(&file).unwrap();
    let times: Vec<&str> = (written.lines())
        .filter(|line| line.contains("-->"))
        .collect();
    assert_eq!(times, expected);
    assert!(written.contains("a line") && written.contains("another"));
}

/// The file of an extraction holds what the output holds, so a line a
/// sync moves before 0 is in neither
#[test]
fn the_file_of_a_synced_tracks_extraction_lacks_what_the_output_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &stretched_source());
    let file = dir.path().join("lines.srt");
    job.tracks = vec![MuxedTrack {
        tap: Some(file.clone()),
        ..synced(kept(1, 101), -2000, None)
    }];
    run(&job).unwrap();

    let written = std::fs::read_to_string(&file).unwrap();
    assert!(!written.contains("a line"));
    assert!(written.contains("00:00:02,000 --> "));
    assert_eq!(packets(&job), [packet(1, 2000, b"another")]);
}

/// Each file is moved by itself when it holds a block before 0, as
/// mkvmerge moves each of its files. A sync counts from the moved times
#[test]
fn a_block_before_0_moves_the_tracks_of_its_own_file_alone() {
    let early = matroska(vec![
        info(None),
        Element::Master(
            id::TRACKS,
            vec![
                entry(1, 201, 2, "A_AC3", Vec::new()),
                entry(2, 202, 2, "A_AC3", Vec::new()),
            ],
        ),
        cluster(
            0,
            vec![
                simple_block(2, -10, b"early"),
                simple_block(1, 0, b"dub 0"),
                simple_block(1, 30, b"dub 30"),
            ],
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &early);
    job.tracks = vec![kept(1, 101), of_extra(1, 201)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"video"),
            packet(2, 10, b"dub 0"),
            packet(1, 40, b"more video"),
            packet(2, 40, b"dub 30"),
        ]
    );

    job.tracks[1] = synced(of_extra(1, 201), 5, None);
    run(&job).unwrap();
    let dub: Vec<u128> = (packets(&job).iter())
        .filter(|(number, ..)| *number == 2)
        .map(|(_, millis, _)| *millis)
        .collect();
    assert_eq!(dub, [15, 45]);
}

/// A job reads several files, so what fails in an extra names the file
#[test]
fn what_fails_in_an_extra_names_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), b"no Matroska file");
    job.tracks.push(of_extra(1, 201));

    let refused = run(&job).unwrap_err().to_string();
    assert!(refused.starts_with("extra.mka: "), "{refused}");
}

/// Ten seconds of a video frame every 40 ms on track 1 and an audio frame
/// every 32 ms on track 2, in clusters of a second, with a line of
/// subtitles on track 3 every two seconds. Each block lies in the file
/// where its time puts it
fn dense_film() -> Vec<u8> {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(2, 102, 2, "A_AC3", Vec::new()),
            entry(3, 103, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let mut segment = vec![info(None), tracks];
    for second in 0..10u64 {
        let mut blocks = Vec::new();
        for millis in 0..1000i16 {
            let at = second * 1000 + millis as u64;
            if at.is_multiple_of(40) {
                blocks.push(simple_block(1, millis, b"a video frame"));
            }
            if at.is_multiple_of(32) {
                blocks.push(simple_block(2, millis, b"audio"));
            }
            if at % 2000 == 500 {
                blocks.push(simple_block(3, millis, b"a line"));
            }
        }
        segment.push(cluster(second * 1000, blocks));
    }

    matroska(segment)
}

/// The time of each packet of the output in the file's order, with its
/// track's number there
fn times(job: &Mux) -> Vec<(u128, u64)> {
    let of_packets = packets(job).into_iter();

    of_packets
        .map(|(number, millis, _)| (millis, number))
        .collect()
}

/// A shifted track shares the one read of its file, and its packets go
/// out where their new times put them among the others: a file whose
/// blocks lie in the order of their times comes out in that order too,
/// whichever way a track is moved, and each track keeps the packets from
/// 0 on. mkvmerge places a shifted track by its new times
/// (`src/merge/generic_packetizer.cpp:1476-1494`)
#[test]
fn a_shifted_track_is_placed_among_the_others_by_its_new_times() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &dense_film());
    let of_track = |job: &Mux, number: u64| -> Vec<u128> {
        let of = times(job).into_iter().filter(|(_, track)| *track == number);
        of.map(|(millis, _)| millis).collect()
    };
    let in_time_order = |job: &Mux| {
        let written: Vec<u128> = times(job).into_iter().map(|(millis, _)| millis).collect();
        let mut sorted = written.clone();
        sorted.sort();
        written == sorted
    };
    let audio_times = |shift: i64| -> Vec<u128> {
        let moved = (0..10_000i64).step_by(32).map(|at| at + shift);
        moved.filter(|at| *at >= 0).map(|at| at as u128).collect()
    };

    for shift in [-700, -32, 250, 3000] {
        job.tracks[1] = synced(kept(2, 102), shift, None);
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        assert!(in_time_order(&job), "the audio moved by {shift} ms");
        assert_eq!(of_track(&job, 2), audio_times(shift));
        assert_eq!(of_track(&job, 1).len(), 250);
        assert_eq!(of_track(&job, 3), [500, 2500, 4500, 6500, 8500]);
    }

    // two tracks moved against each other, and against the third
    job.tracks[1] = synced(kept(2, 102), -400, None);
    job.tracks[2] = synced(kept(3, 103), 1250, None);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert!(in_time_order(&job));
    assert_eq!(of_track(&job, 2), audio_times(-400));
    assert_eq!(of_track(&job, 3), [1750, 3750, 5750, 7750, 9750]);
}

/// A file the muxer wrote has a cue point for each line of its subtitles
/// and counts them in its own statistics, so a stretched subtitle track of
/// it is read by its cue points. What comes out is what the read of every
/// cluster gives of a file that has no cue points: the lines at their
/// stretched times, among the others
#[test]
fn a_stretched_track_of_a_file_with_cue_points_comes_out_as_by_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    let source = dense_film();
    // the muxer's own file of the film, which has the Cues
    let mut copy = job(dir.path(), &source);
    copy.output = dir.path().join("with-cues.mkv");
    run(&copy).unwrap();
    let with_cues = std::fs::read(&copy.output).unwrap();

    let stretched = |source: &[u8]| {
        let dir = tempfile::tempdir().unwrap();
        let mut job = job(dir.path(), source);
        job.tracks[2] = synced(kept(3, 103), -100, Some((25, 24)));
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());
        packets(&job)
    };
    let by_cues = stretched(&with_cues);
    assert_eq!(by_cues, stretched(&source));

    let lines: Vec<u128> = (by_cues.iter())
        .filter(|(number, ..)| *number == 3)
        .map(|(_, millis, _)| *millis)
        .collect();
    // 500 ms * 25/24 - 100 ms, and so on
    assert_eq!(lines, [421, 2504, 4588, 6671, 8754]);
}

/// Statistics count a track's frames. They tell how many blocks a
/// subtitle track has where they are the file's own, which the app that
/// counted them says: the file's WritingApp. Statistics that came with the
/// track from another file may count blocks this file does not have
#[test]
fn a_subtitle_tracks_blocks_are_counted_by_the_files_own_statistics() {
    use crate::extract::subtitle_blocks_counted;

    let dir = tempfile::tempdir().unwrap();
    let mut copy = job(dir.path(), &dense_film());
    run(&copy).unwrap();
    let own = output(&copy);
    let counted = |file: &MatroskaFile<File>| -> Vec<Option<u64>> {
        let entries = file.tracks().iter();
        entries
            .map(|entry| subtitle_blocks_counted(file, entry))
            .collect()
    };
    // the video and the audio track are no subtitles
    assert_eq!(counted(&own), [None, None, Some(5)]);

    // the film as another app wrote it, with the statistics it took over
    let written = std::fs::read(&copy.output).unwrap();
    let app = crate::APP.as_bytes();
    let at = written.windows(app.len()).position(|bytes| bytes == app);
    let mut taken_over = written.clone();
    taken_over[at.unwrap()] ^= 0x20;
    copy.output = dir.path().join("taken-over.mkv");
    std::fs::write(&copy.output, taken_over).unwrap();
    assert_eq!(counted(&output(&copy)), [None, None, None]);
}

/// What a mux of `job` tells of its progress, from 0 on
fn progress_of(job: &Mux) -> Vec<f32> {
    let mut told = vec![0.0];
    mux(
        job,
        &testing::ffmpeg(),
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    )
    .unwrap();

    told
}

fn assert_never_goes_back(told: &[f32]) {
    for step in told.windows(2) {
        assert!(step[0] <= step[1], "back from {} to {}", step[0], step[1]);
    }
}

/// The progress counts every reader's file: the input, which a stretched
/// track makes a second reader read through again, and the extra. It
/// never goes back, it ends at the whole, and it comes there step by step
#[test]
fn a_mux_of_several_readers_tells_its_progress_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &long_film(), &long_film());
    job.tracks = vec![
        kept(2, 102),
        synced(kept(1, 101), 250, Some((25, 24))),
        of_extra(2, 102),
    ];
    job.tracks[2].uid = 0x0D0D;
    let told = progress_of(&job);

    assert_eq!(told.last(), Some(&1.0));
    assert!(told.len() > 10, "told of {} steps", told.len());
    assert_never_goes_back(&told);
    let halfway = told.iter().filter(|share| **share <= 0.5).count();
    assert!(halfway > 3, "the first half is told of in {halfway} steps");
    let late = told.iter().filter(|share| (0.9..1.0).contains(*share));
    assert!(late.count() > 3, "the last tenth is told of step by step");
}

/// The long film with its one line of subtitles in the cluster at
/// `cluster_of_line`, as the muxer writes it: its Cues list the line, and
/// its statistics are its own
fn long_film_with_cues(cluster_of_line: u64) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let mut copy = job(dir.path(), &long_film_with_its_line_in(cluster_of_line));
    copy.tracks = vec![kept(1, 101), kept(2, 102)];
    run(&copy).unwrap();

    std::fs::read(&copy.output).unwrap()
}

/// A reader that goes by the cue points reads a few bytes of its file,
/// wherever its track's blocks lie, so its place says nothing of how far
/// the mux has come. The progress follows the readers that read their
/// files through, and ends at the whole
#[test]
fn the_progress_of_a_mux_follows_the_readers_that_read_their_files_through() {
    let dir = tempfile::tempdir().unwrap();
    // the reader of the subtitles goes straight to their one line, at the
    // film's end, before the other reader has read a tenth of the film
    let mut job = job(dir.path(), &long_film_with_cues(399));
    job.tracks = vec![kept(2, 102), synced(kept(1, 101), 250, Some((25, 24)))];
    let told = progress_of(&job);

    assert_eq!(told.last(), Some(&1.0));
    assert_never_goes_back(&told);
    // the one reader that reads the file through fills its buffer a dozen
    // times, and each fill is a step
    let halfway = told.iter().filter(|share| **share <= 0.5).count();
    assert!(halfway > 3, "the first half is told of in {halfway} steps");
    let late = told.iter().any(|share| (0.75..1.0).contains(share));
    assert!(late, "the last quarter is told of before the end: {told:?}");

    // with no other reader, and the one line at the film's start, the end
    // is told all the same
    let mut job = super::tests::job(dir.path(), &long_film_with_cues(0));
    job.tracks = vec![synced(kept(1, 101), 250, Some((25, 24)))];
    let told = progress_of(&job);
    assert_eq!(told.last(), Some(&1.0));
    assert_never_goes_back(&told);
}

/// A cancel stops a mux of several readers: of two files, and of one file
/// that a stretched track makes a second reader read
#[test]
fn a_mux_of_several_readers_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &long_film(), &long_film());
    let of_two_files = vec![
        kept(2, 102),
        MuxedTrack {
            uid: 0x0D0D,
            ..of_extra(2, 102)
        },
    ];
    let of_one_file_twice = vec![kept(2, 102), synced(kept(1, 101), 250, Some((25, 24)))];
    for tracks in [of_two_files, of_one_file_twice] {
        job.tracks = tracks;
        let cancel = AtomicBool::new(false);
        let result = mux(
            &job,
            &testing::ffmpeg(),
            &mut |share| {
                if share >= 0.1 {
                    cancel.store(true, Relaxed);
                }
            },
            &cancel,
        );
        assert!(
            matches!(result, Err(MuxError::Cancelled)),
            "cancelled at a tenth of the files, and ended {result:?}"
        );
    }
}

/// `film` as the muxer writes it: with a cue point for each line of its
/// subtitles, and statistics of its own that count them
fn with_cues(film: &[u8]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let copy = job(dir.path(), film);
    run(&copy).unwrap();

    std::fs::read(&copy.output).unwrap()
}

/// `file` as another app wrote it, with the statistics it took over. No
/// reader goes by its cue points
fn without_statistics_of_its_own(file: &[u8]) -> Vec<u8> {
    let app = crate::APP.as_bytes();
    let at = file.windows(app.len()).position(|bytes| bytes == app);
    let mut taken_over = file.to_vec();
    taken_over[at.unwrap()] ^= 0x20;

    taken_over
}

/// Where the last video frame of the dense film starts in `file`
fn last_video_frame(file: &[u8]) -> usize {
    let frame = b"a video frame";
    let found = file.windows(frame.len()).rposition(|bytes| bytes == frame);

    found.unwrap()
}

/// The lines the mux of `source` gives of its subtitle track alone,
/// stretched by 25/24 and moved 100 ms earlier, and the warnings of the mux
fn stretched_lines(source: &[u8]) -> (Vec<WrittenPacket>, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), source);
    job.tracks = vec![synced(kept(3, 103), -100, Some((25, 24)))];
    let warnings = run(&job).unwrap();

    (packets(&job), warnings)
}

/// A reader that goes by the cue points reads the blocks of its tracks and
/// nothing of the others': damage in a block of the video, which the read
/// of every cluster meets and warns of, is nothing it comes by
#[test]
fn a_reader_by_cue_points_reads_nothing_of_the_other_tracks() {
    let mut film = with_cues(&dense_film());
    // the last video frame is a SimpleBlock, and gets a size no block has
    let frame = last_video_frame(&film);
    assert_eq!(
        film[frame - 6],
        0xA3,
        "a SimpleBlock of 13 bytes in track 1"
    );
    film[frame - 5] = 0xFF;

    let (by_cues, warnings) = stretched_lines(&film);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(by_cues.len(), 5);

    let (walked, warnings) = stretched_lines(&without_statistics_of_its_own(&film));
    assert_eq!(walked, by_cues);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// A file with a block before 0 has every track moved later. A reader that
/// goes by the cue points sees no block of another track, so where no
/// other reader of its file meets that block, it looks for it before it
/// gives a packet
#[test]
fn a_reader_by_cue_points_alone_still_finds_a_block_before_0() {
    let mut film = with_cues(&dense_film());
    // the first video frame, 40 ms before its cluster's Timestamp of 0
    let frame = b"a video frame";
    let first = film.windows(frame.len()).position(|bytes| bytes == frame);
    let first = first.unwrap();
    assert_eq!(
        film[first - 6],
        0xA3,
        "a SimpleBlock of 13 bytes in track 1"
    );
    film[first - 3..first - 1].copy_from_slice(&(-40i16).to_be_bytes());

    let (by_cues, _) = stretched_lines(&film);
    let (walked, _) = stretched_lines(&without_statistics_of_its_own(&film));
    assert_eq!(by_cues, walked);
    // (500 ms + 40 ms) * 25/24 - 100 ms, where 421 ms is the line unmoved
    assert!((462..=463).contains(&by_cues[0].1), "{:?}", by_cues[0]);
}

/// Cue points may be wrong where the count of them is right: a file that
/// was edited in place can keep stale ones. The blocks are whole all the
/// same, so the mux reads the file again cluster by cluster, and what
/// comes out is what a file without cue points gives. mkvmerge reads no
/// cue points for a mux, and writes such a file
#[test]
fn cue_points_that_lead_astray_leave_the_mux_to_the_read_of_every_cluster() {
    let source = dense_film();
    let astray = with_a_cue_point_astray(&with_cues(&source), 3);

    let (lines, warnings) = stretched_lines(&astray);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(lines, stretched_lines(&source).0);
    assert_eq!(lines.len(), 5);

    // beside the tracks that share the one read of the file
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &astray);
    job.tracks[2] = synced(kept(3, 103), -100, Some((25, 24)));
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let of_lines = |job: &Mux| -> Vec<u128> {
        let all = times(job).into_iter();
        let lines = all.filter(|(_, track)| *track == 3);
        lines.map(|(millis, _)| millis).collect()
    };
    assert_eq!(of_lines(&job), [421, 2504, 4588, 6671, 8754]);
    assert_eq!(times(&job).len(), 250 + 313 + 5);
}

/// Ten seconds of a video frame of 8 kB every 40 ms on track 1, 2 MB in
/// all, in clusters of a second, and one line of subtitles on track 3 at
/// 9 s
fn film_of_large_frames() -> Vec<u8> {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(3, 103, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let mut segment = vec![info(None), tracks];
    for second in 0..10u64 {
        let frames = (0..1000i16).step_by(40);
        let mut blocks: Vec<Element> = frames
            .map(|millis| simple_block(1, millis, &[7; 8000]))
            .collect();
        if second == 9 {
            blocks.insert(1, simple_block(3, 0, b"the line"));
        }
        segment.push(cluster(second * 1000, blocks));
    }

    matroska(segment)
}

/// A track that is moved earlier holds the others back for as long as its
/// shift, and the mux holds their packets until then. It holds no more
/// than the job's bound, and fails past it with the file named: the read
/// of an extra's file names that file
#[test]
fn a_mux_that_would_hold_more_than_its_bound_fails() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film_of_large_frames());
    // 8 seconds of the video wait for the line, 1.6 MB
    job.tracks = vec![kept(1, 101), synced(kept(3, 103), -8000, None)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    let written = times(&job);
    assert_eq!(written.len(), 251);
    assert_eq!(written[26], (1000, 2), "the line among the frames at 1 s");

    job.most_held_bytes = 1 << 20;
    let refused = run(&job).unwrap_err();
    assert!(matches!(refused, MuxError::Failed(_)), "{refused:?}");
    assert!(refused.to_string().contains("more than 1 MiB"), "{refused}");

    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &film_of_large_frames());
    job.tracks = vec![
        kept(2, 102),
        of_extra(1, 101),
        synced(of_extra(3, 103), -8000, None),
    ];
    job.most_held_bytes = 1 << 20;
    let refused = run(&job).unwrap_err().to_string();
    assert!(
        refused.starts_with("extra.mka: more than 1 MiB"),
        "{refused}"
    );
}

/// The packets that wait for a shifted track go out in the order their
/// file has them, whatever their times: a video track's frames lie in the
/// order they are decoded in, and a frame shown earlier may come later
#[test]
fn packets_that_wait_for_a_shifted_track_keep_their_files_order() {
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_MPEG4/ISO/AVC", Vec::new()),
            entry(3, 103, 17, "S_TEXT/UTF8", Vec::new()),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, b"shown first"),
        simple_block(1, 120, b"shown fourth"),
        simple_block(1, 40, b"shown second"),
        simple_block(1, 80, b"shown third"),
        simple_block(1, 160, b"shown fifth"),
        simple_block(3, 200, b"a line"),
        simple_block(1, 200, b"shown sixth"),
    ];
    let source = matroska(vec![info(None), tracks, cluster(0, blocks)]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &source);
    job.tracks = vec![kept(1, 101), synced(kept(3, 103), -150, None)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    let video: Vec<u128> = (packets(&job).iter())
        .filter(|(number, ..)| *number == 1)
        .map(|(_, millis, _)| *millis)
        .collect();
    assert_eq!(video, [0, 120, 40, 80, 160, 200]);
    let line = packets(&job).into_iter().find(|(number, ..)| *number == 2);
    assert_eq!(line.unwrap().1, 50);
}

/// A VobSub picture, an SPU, that says in itself that it stops showing
/// after `stop_delay` units of 1024/90000 s
fn vobsub_picture(stop_delay: u16) -> Vec<u8> {
    let mut picture = vec![0x00, 0x10, 0x00, 0x04];
    // the first control sequence starts the display at once, and names
    // the second, which stops it and names itself as the last
    picture.extend([0x00, 0x00, 0x00, 0x0A, 0x01, 0xFF]);
    picture.extend(stop_delay.to_be_bytes());
    picture.extend([0x00, 0x0A, 0x02, 0xFF]);

    picture
}

/// A VobSub picture says in itself when it stops showing, and a player
/// may go by that. So a picture whose packet a stretch makes last longer
/// stops when its packet ends, as mkvmerge has it
/// (`src/output/p_vobsub.cpp:62-83`). A shift leaves a packet's length,
/// and so its picture, as they are
#[test]
fn a_stretched_vobsub_picture_stops_when_its_packet_ends() {
    // 175 * 1024 / 90000 s are 1991.1 ms
    let picture = vobsub_picture(175);
    let lasting = vec![Element::uint(BLOCK_DURATION, 1991)];
    let source = matroska(vec![
        info(None),
        Element::Master(id::TRACKS, vec![entry(1, 101, 17, "S_VOBSUB", Vec::new())]),
        cluster(0, vec![block_group(1, 1000, &picture, lasting)]),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &source);
    let written = |job: &Mux| {
        assert_eq!(run(job).unwrap(), Vec::<String>::new());
        let mut reader = output(job);
        let (_, packet) = reader.next_packet().unwrap().unwrap();
        (packet.duration, packet.frames.only().unwrap().to_vec())
    };

    job.tracks = vec![synced(kept(1, 101), 0, Some((2, 1)))];
    let (lasts, stretched) = written(&job);
    assert_eq!(lasts, Some(Duration::from_millis(3982)));
    // 3982 ms are 358,380 ticks of 90 kHz, and 349 whole units of 1024
    assert_eq!(stretched, vobsub_picture(349));

    job.tracks = vec![synced(kept(1, 101), 500, None)];
    assert_eq!(written(&job), (Some(Duration::from_millis(1991)), picture));
}

/// An extra's times count by its own TimestampScale, and the output's by
/// the input's. Each time of the extra goes to the tick of the output
/// that is nearest to it
#[test]
fn an_extras_times_go_to_the_ticks_of_the_inputs_scale() {
    let tenths = Element::Master(id::INFO, vec![Element::uint(id::TIMESTAMP_SCALE, 100_000)]);
    let extra = matroska(vec![
        tenths,
        Element::Master(id::TRACKS, vec![entry(1, 201, 2, "A_AC3", Vec::new())]),
        cluster(
            0,
            vec![
                // 1.4 ms, 1.6 ms and 30 ms
                simple_block(1, 14, b"dub a"),
                simple_block(1, 16, b"dub b"),
                simple_block(1, 300, b"dub c"),
            ],
        ),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), &extra);
    job.tracks = vec![kept(1, 101), of_extra(1, 201)];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(output(&job).info().timestamp_scale, 1_000_000);
    let dub: Vec<u128> = (packets(&job).iter())
        .filter(|(number, ..)| *number == 2)
        .map(|(_, millis, _)| *millis)
        .collect();
    assert_eq!(dub, [1, 2, 30]);
}

/// What a reader meets in an extra and goes on from is warned of with the
/// extra's file named
#[test]
fn a_warning_of_an_extras_read_names_its_file() {
    let whole = long_film();
    let cut = &whole[..whole.len() - 1000];
    let dir = tempfile::tempdir().unwrap();
    let mut job = job_with_extra(dir.path(), &film(Vec::new()), cut);
    job.tracks = vec![kept(1, 101), of_extra(2, 102)];

    let warnings = run(&job).unwrap();
    let [warning] = &warnings[..] else {
        panic!("one warning of the cut, got {warnings:?}");
    };
    assert!(
        warning.starts_with("extra.mka: the source ends inside an element at byte "),
        "{warning}"
    );
}
