//! What the mux step decides of a WebM output: that its blocks lie in the
//! order of their times whatever order its sources have them in, what it
//! keeps of the input's chapters and tags, and how it refuses a track WebM
//! does not hold. What the muxer makes of a WebM file is muxkit's, and its
//! own tests hold it to the WebM guidelines

use std::path::Path;

use muxkit::testing::{ebml_header, simple_tag, tag};
use muxkit::{DocType, id};

use super::tests::{comments, entry, file_with_t35_additions, film, job, kept, output, run};
use super::{Mux, MuxError, MuxedTrack, Source};
use crate::spec::TrackSync;
use crate::testing::{Element, cluster, matroska, simple_block};

const CHAPTER_UID: u32 = 0x73C4;
const CHAPTER_TIME_START: u32 = 0x91;
const CHAPTER_FLAG_HIDDEN: u32 = 0x98;
const CHAPTER_TRACK: u32 = 0x8F;
const CHAPTER_TRACK_UID: u32 = 0x89;
const CHAPTER_DISPLAY: u32 = 0x80;
const CHAP_STRING: u32 = 0x85;
const EDITION_FLAG_ORDERED: u32 = 0x45DD;

/// The tracks of a film that WebM holds: VP9 video numbered 1 with the UID
/// 101, and Opus audio numbered 2 with the UID 102
fn tracks() -> Element {
    Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_VP9", Vec::new()),
            entry(2, 102, 2, "A_OPUS", Vec::new()),
        ],
    )
}

fn info_at(scale: u64) -> Element {
    Element::Master(id::INFO, vec![Element::uint(id::TIMESTAMP_SCALE, scale)])
}

/// A film whose file holds its video's blocks ahead of its audio's: the
/// time goes back where the audio starts
fn film_track_after_track() -> Vec<u8> {
    let video = vec![
        simple_block(1, 0, b"v0"),
        simple_block(1, 40, b"v40"),
        simple_block(1, 80, b"v80"),
    ];
    let audio = vec![
        simple_block(2, 0, b"a0"),
        simple_block(2, 20, b"a20"),
        simple_block(2, 60, b"a60"),
        simple_block(2, 100, b"a100"),
    ];

    matroska(vec![
        info_at(1_000_000),
        tracks(),
        cluster(0, video),
        cluster(0, audio),
    ])
}

/// The mux of `source` into `out.webm`, keeping its two tracks
fn webm_job(dir: &Path, source: &[u8]) -> Mux {
    let mut job = job(dir, source);
    job.output = dir.join("out.webm");
    job.webm = true;
    job.tracks = vec![kept(1, 101), kept(2, 102)];

    job
}

/// Each packet of the output in the file's order: its track's number, its
/// time in milliseconds and its frame
fn packets(job: &Mux) -> Vec<(u64, u128, Vec<u8>)> {
    let mut reader = output(job);
    let mut packets = Vec::new();
    while let Some((number, packet)) = reader.next_packet().unwrap() {
        let frame = packet.frames.iter().next().unwrap().to_vec();
        packets.push((number, packet.time.as_millis(), frame));
    }

    packets
}

fn packet(number: u64, millis: u128, frame: &[u8]) -> (u64, u128, Vec<u8>) {
    (number, millis, frame.to_vec())
}

fn shifted(track: MuxedTrack, shift_ms: i64) -> MuxedTrack {
    MuxedTrack {
        sync: Some(TrackSync {
            shift_ms,
            stretch: None,
        }),
        ..track
    }
}

/// "All absolute (block + cluster) timecodes MUST be monotonically
/// increasing" (WebM guidelines, "Muxer Guidelines"). A file may hold its
/// blocks in another order, and a Matroska output keeps that order. A WebM
/// output has each track's blocks where their times belong.
///
/// Of two blocks at one time the one of the earlier track of the output
/// goes first, as in mkvmerge's files. The guidelines want the audio
/// ahead of the video there. That is the plan's question 29, which is
/// open, and this test holds what is built until it is answered
#[test]
fn a_webm_outputs_blocks_lie_in_the_order_of_their_times() {
    let dir = tempfile::tempdir().unwrap();
    let job = webm_job(dir.path(), &film_track_after_track());
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());

    assert_eq!(output(&job).doc_type(), DocType::WebM);
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"v0"),
            packet(2, 0, b"a0"),
            packet(2, 20, b"a20"),
            packet(1, 40, b"v40"),
            packet(2, 60, b"a60"),
            packet(1, 80, b"v80"),
            packet(2, 100, b"a100"),
        ]
    );

    // the audio track first in the output
    let mut audio_first = webm_job(dir.path(), &film_track_after_track());
    audio_first.tracks.reverse();
    assert_eq!(run(&audio_first).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&audio_first)[..3],
        [
            packet(1, 0, b"a0"),
            packet(2, 0, b"v0"),
            packet(1, 20, b"a20")
        ]
    );

    let mut as_matroska = webm_job(dir.path(), &film_track_after_track());
    as_matroska.output = dir.path().join("out.mkv");
    as_matroska.webm = false;
    assert_eq!(run(&as_matroska).unwrap(), Vec::<String>::new());
    assert_eq!(output(&as_matroska).doc_type(), DocType::Matroska);
    let times: Vec<u128> = (packets(&as_matroska).iter())
        .map(|(_, time, _)| *time)
        .collect();
    assert_eq!(times, [0, 40, 80, 0, 20, 60, 100]);
}

/// Two blocks of two files at one time: the one of the earlier track of
/// the output goes first, as between two tracks of one file. A Matroska
/// output gives the input's the lead
#[test]
fn of_two_files_blocks_at_one_time_the_earlier_tracks_goes_first_in_a_webm_output() {
    let dir = tempfile::tempdir().unwrap();
    let film = matroska(vec![
        info_at(1_000_000),
        tracks(),
        cluster(
            0,
            vec![simple_block(1, 0, b"v0"), simple_block(1, 40, b"v40")],
        ),
    ]);
    let dub = matroska(vec![
        info_at(1_000_000),
        Element::Master(id::TRACKS, vec![entry(1, 201, 2, "A_VORBIS", Vec::new())]),
        cluster(
            0,
            vec![simple_block(1, 0, b"d0"), simple_block(1, 40, b"d40")],
        ),
    ]);
    let extra = dir.path().join("dub.mka");
    std::fs::write(&extra, dub).unwrap();
    let mut job = webm_job(dir.path(), &film);
    job.sources.push(Source::Matroska(extra));
    // the dub ahead of the film's video
    job.tracks = vec![
        MuxedTrack {
            source: 1,
            label: "A0".to_owned(),
            ..kept(1, 201)
        },
        kept(1, 101),
    ];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"d0"),
            packet(2, 0, b"v0"),
            packet(1, 40, b"d40"),
            packet(2, 40, b"v40"),
        ]
    );

    job.output = dir.path().join("out.mkv");
    job.webm = false;
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job)[..2],
        [packet(2, 0, b"v0"), packet(1, 0, b"d0")]
    );
}

/// A lace of four frames of 20 ms each at 0, moved 30 ms earlier, keeps
/// its two frames from 10 ms on, and so starts at 10 ms. It lies behind
/// the video's block at 0, where its new start belongs, and not ahead of
/// it, where its own time would put it: no block of a WebM file goes back
#[test]
fn a_lace_that_a_shift_cuts_at_0_lies_where_its_first_kept_frame_starts() {
    const DEFAULT_DURATION: u32 = 0x23E383;
    // the flags of a keyframe whose frames are laced at one size
    const KEY_OF_ONE_SIZE: u8 = 0x84;
    let dir = tempfile::tempdir().unwrap();
    let lace = |timecode: i16, frames: &[u8; 8]| {
        // one less than its count of frames, then the frames
        let mut payload = vec![3];
        payload.extend_from_slice(frames);
        let block = muxkit::testing::block(2, timecode, KEY_OF_ONE_SIZE, &payload);
        Element::Data(id::SIMPLE_BLOCK, block)
    };
    let lasting = vec![Element::uint(DEFAULT_DURATION, 20_000_000)];
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_VP9", Vec::new()),
            entry(2, 102, 2, "A_OPUS", lasting),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, b"v0"),
        lace(0, b"a0a1a2a3"),
        simple_block(1, 40, b"v40"),
        simple_block(1, 80, b"v80"),
        lace(80, b"b0b1b2b3"),
        simple_block(1, 120, b"v120"),
    ];
    let source = matroska(vec![info_at(1_000_000), tracks, cluster(0, blocks)]);
    // each block of the output: its track, its time and its frames
    let laces = |job: &Mux| -> Vec<(u64, u128, Vec<Vec<u8>>)> {
        let mut reader = output(job);
        let mut blocks = Vec::new();
        while let Some((number, packet)) = reader.next_packet().unwrap() {
            let frames = packet.frames.iter().map(<[u8]>::to_vec).collect();
            blocks.push((number, packet.time.as_millis(), frames));
        }
        blocks
    };
    let of = |frames: &[&[u8]]| -> Vec<Vec<u8>> { frames.iter().map(|f| f.to_vec()).collect() };

    let mut job = webm_job(dir.path(), &source);
    job.tracks[1] = shifted(kept(2, 102), -30);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        laces(&job),
        [
            (1, 0, of(&[b"v0"])),
            (2, 10, of(&[b"a2", b"a3"])),
            (1, 40, of(&[b"v40"])),
            (2, 50, of(&[b"b0", b"b1", b"b2", b"b3"])),
            (1, 80, of(&[b"v80"])),
            (1, 120, of(&[b"v120"])),
        ]
    );
}

/// A track whose own blocks go back in time cannot be a WebM file's, and
/// the mux fails. The message names the track by the job's label for it:
/// here the track that is third in its file, numbered 3 there, and first
/// in the output. The same job writes a Matroska file
#[test]
fn a_track_whose_own_blocks_go_back_fails_a_webm_job_by_the_tracks_label() {
    let dir = tempfile::tempdir().unwrap();
    let tracks = Element::Master(
        id::TRACKS,
        vec![
            entry(1, 101, 1, "V_VP9", Vec::new()),
            entry(2, 102, 2, "A_OPUS", Vec::new()),
            entry(3, 103, 2, "A_VORBIS", Vec::new()),
        ],
    );
    let blocks = vec![
        simple_block(1, 0, b"v0"),
        simple_block(2, 0, b"a0"),
        simple_block(3, 0, b"b0"),
        simple_block(3, 60, b"b60"),
        simple_block(3, 20, b"b20"),
        simple_block(1, 40, b"v40"),
        simple_block(2, 40, b"a40"),
    ];
    let source = matroska(vec![info_at(1_000_000), tracks, cluster(0, blocks)]);
    let mut job = webm_job(dir.path(), &source);
    job.tracks = vec![kept(3, 103), kept(1, 101), kept(2, 102)];

    let Err(MuxError::Failed(why)) = run(&job) else {
        panic!("a block that goes back is no WebM file's");
    };
    assert_eq!(
        why,
        "track 2 has a block at 20 ms, after a block at 60 ms. The times of a WebM file's \
         blocks never go back"
    );

    job.output = dir.path().join("out.mkv");
    job.webm = false;
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
}

/// A synced track of a WebM output lies where its new times put it among
/// the others, and a track of another file where its times do
#[test]
fn a_webm_output_places_a_synced_track_and_a_track_of_an_extra_by_their_times() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = webm_job(dir.path(), &film_track_after_track());
    job.tracks[1] = shifted(kept(2, 102), 30);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"v0"),
            packet(2, 30, b"a0"),
            packet(1, 40, b"v40"),
            packet(2, 50, b"a20"),
            packet(1, 80, b"v80"),
            packet(2, 90, b"a60"),
            packet(2, 130, b"a100"),
        ]
    );

    // a dub in a file of its own, whose blocks lie between the film's
    let dub = vec![simple_block(1, 10, b"d10"), simple_block(1, 70, b"d70")];
    let dub = matroska(vec![
        info_at(1_000_000),
        Element::Master(id::TRACKS, vec![entry(1, 201, 2, "A_VORBIS", Vec::new())]),
        cluster(0, dub),
    ]);
    let extra = dir.path().join("dub.mka");
    std::fs::write(&extra, dub).unwrap();
    let mut job = webm_job(dir.path(), &film_track_after_track());
    job.sources.push(Source::Matroska(extra));
    job.tracks = vec![
        kept(1, 101),
        MuxedTrack {
            source: 1,
            label: "A0".to_owned(),
            ..kept(1, 201)
        },
    ];
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        packets(&job),
        [
            packet(1, 0, b"v0"),
            packet(2, 10, b"d10"),
            packet(1, 40, b"v40"),
            packet(2, 70, b"d70"),
            packet(1, 80, b"v80"),
        ]
    );
}

/// "The TimecodeScale element SHOULD be set to a default of 1.000.000
/// nanoseconds" (WebM guidelines, "Muxer Guidelines"). A Matroska output
/// keeps its input's scale. A WebM output counts in milliseconds, and a
/// time between two of them is written on the nearer one
#[test]
fn a_webm_output_counts_in_milliseconds_whatever_its_input_counts_in() {
    let dir = tempfile::tempdir().unwrap();
    // ticks of a tenth of a millisecond: blocks at 0, 20.4 and 40.7 ms
    let blocks = vec![
        simple_block(1, 0, b"v0"),
        simple_block(2, 204, b"a20.4"),
        simple_block(1, 407, b"v40.7"),
    ];
    let source = matroska(vec![info_at(100_000), tracks(), cluster(0, blocks)]);

    let job = webm_job(dir.path(), &source);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(output(&job).info().timestamp_scale, 1_000_000);
    let times: Vec<u128> = packets(&job).iter().map(|(_, time, _)| *time).collect();
    assert_eq!(times, [0, 20, 41]);

    // the audio alone, which a Matroska file counts in less than a sample
    let mut audio_alone = webm_job(dir.path(), &source);
    audio_alone.tracks = vec![kept(2, 102)];
    assert_eq!(run(&audio_alone).unwrap(), Vec::<String>::new());
    assert_eq!(output(&audio_alone).info().timestamp_scale, 1_000_000);

    let mut as_matroska = webm_job(dir.path(), &source);
    as_matroska.output = dir.path().join("out.mkv");
    as_matroska.webm = false;
    assert_eq!(run(&as_matroska).unwrap(), Vec::<String>::new());
    assert_eq!(output(&as_matroska).info().timestamp_scale, 100_000);
}

/// A track of a codec that WebM does not hold fails the mux ahead of the
/// output, and the message names the track as the job does. The plan
/// refuses such a job by the codec the probe names
/// (`SpecError::NotInWebm`), and this holds for a file that changed since
#[test]
fn a_track_webm_does_not_hold_fails_the_mux_by_the_tracks_label() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = webm_job(dir.path(), &film(Vec::new()));
    job.tracks = vec![kept(2, 102)];

    let Err(MuxError::Failed(why)) = run(&job) else {
        panic!("an AC-3 track is no WebM file's");
    };
    assert_eq!(
        why,
        "track 1: a WebM file holds no track of the codec A_AC3"
    );
    assert!(!job.output.exists());
}

/// What an entry's BlockAdditionMapping says of the BlockMores of a
/// BlockAddID, a reader of a WebM file knows by the ID: "For VP9, 0x01 is
/// reserved and 0x04 indicates ITU T.35 metadata" (WebM guidelines, the
/// table's BlockAddID). So a WebM output has no mapping, whether its input
/// is a WebM file without one or a Matroska file with one, and its blocks
/// keep their BlockMores
#[test]
fn a_webm_output_keeps_the_metadata_of_its_blocks_and_maps_none() {
    let dir = tempfile::tempdir().unwrap();
    let mapped = {
        let mapping = vec![
            Element::uint(id::BLOCK_ADD_ID_VALUE, 4),
            Element::uint(id::BLOCK_ADD_ID_TYPE, 4),
        ];
        let mapping = Element::Master(id::BLOCK_ADDITION_MAPPING, mapping);
        let more = vec![
            Element::uint(id::BLOCK_ADD_ID, 4),
            Element::Data(id::BLOCK_ADDITIONAL, b"hdr10+".to_vec()),
        ];
        let additions = Element::Master(
            id::BLOCK_ADDITIONS,
            vec![Element::Master(id::BLOCK_MORE, more)],
        );
        let blocks = vec![crate::testing::block_group(
            1,
            0,
            b"a frame",
            vec![additions],
        )];
        let tracks = Element::Master(id::TRACKS, vec![entry(1, 101, 1, "V_VP9", vec![mapping])]);

        matroska(vec![info_at(1_000_000), tracks, cluster(0, blocks)])
    };

    for source in [file_with_t35_additions("webm"), mapped] {
        let mut job = webm_job(dir.path(), &source);
        job.tracks = vec![kept(1, 101)];
        assert_eq!(run(&job).unwrap(), Vec::<String>::new());

        let mut reader = output(&job);
        let fields = muxkit::ebml::children(reader.tracks()[0].data()).unwrap();
        let mapped = |f: &muxkit::ebml::Child| f.header.id == id::BLOCK_ADDITION_MAPPING;
        assert!(!fields.iter().any(mapped));
        let (_, first) = reader.next_packet().unwrap().unwrap();
        let additions: Vec<(u64, Vec<u8>)> = (first.additions.iter())
            .map(|(id, data)| (id, data.to_vec()))
            .collect();
        assert_eq!(additions, [(4, b"hdr10+".to_vec())]);
    }
}

/// A WebM output keeps what WebM has of its input's chapters and tags: a
/// chapter's UID, its times and its names, and the tags of the file and
/// of its tracks. What says that a chapter is hidden or belongs to a track
/// goes, and so does a tag of a chapter, without a warning: the user asked
/// for a WebM file. The Matroska output of the same job keeps each
#[test]
fn a_webm_output_keeps_what_webm_has_of_the_inputs_chapters_and_tags() {
    let dir = tempfile::tempdir().unwrap();
    let chapter = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
            Element::uint(CHAPTER_FLAG_HIDDEN, 1),
            Element::Master(CHAPTER_TRACK, vec![Element::uint(CHAPTER_TRACK_UID, 101)]),
            Element::Master(
                CHAPTER_DISPLAY,
                vec![Element::Data(CHAP_STRING, b"the start".to_vec())],
            ),
        ],
    );
    let edition = Element::Master(
        id::EDITION_ENTRY,
        vec![Element::uint(EDITION_FLAG_ORDERED, 1), chapter],
    );
    let of = |target: u32, uid: u64, comment: &str| {
        tag(vec![Element::uint(target, uid)], &[("COMMENT", comment)])
    };
    let mut of_audio = of(id::TAG_TRACK_UID, 102, "of the audio");
    if let Element::Master(_, fields) = &mut of_audio {
        let mut outer = simple_tag("ACTOR", "a name");
        if let Element::Master(_, inner) = &mut outer {
            inner.push(simple_tag("COMMENT", "inside another"));
        }
        fields.push(outer);
    }
    let tags = vec![
        of_audio,
        of(id::TAG_CHAPTER_UID, 71, "of the chapter"),
        tag(Vec::new(), &[("COMMENT", "of the file")]),
    ];
    let source = matroska(vec![
        info_at(1_000_000),
        tracks(),
        Element::Master(id::CHAPTERS, vec![edition]),
        Element::Master(id::TAGS, tags),
        cluster(
            0,
            vec![simple_block(1, 0, b"v0"), simple_block(2, 0, b"a0")],
        ),
    ]);
    // the IDs of every element of the output's chapters, at any depth
    let chapter_ids = |job: &Mux| -> Vec<u32> {
        fn ids(data: &[u8], found: &mut Vec<u32>) {
            for child in muxkit::ebml::children(data).unwrap_or_default() {
                found.push(child.header.id);
                let master = [
                    id::EDITION_ENTRY,
                    id::CHAPTER_ATOM,
                    CHAPTER_DISPLAY,
                    CHAPTER_TRACK,
                ];
                if master.contains(&child.header.id) {
                    ids(child.data, found);
                }
            }
        }
        let reader = output(job);
        let mut found = Vec::new();
        ids(reader.chapters().unwrap().data(), &mut found);
        found
    };

    let job = webm_job(dir.path(), &source);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(
        chapter_ids(&job),
        [
            id::EDITION_ENTRY,
            id::CHAPTER_ATOM,
            CHAPTER_UID,
            CHAPTER_TIME_START,
            CHAPTER_DISPLAY,
            CHAP_STRING,
        ]
    );
    assert_eq!(comments(&job), ["of the audio", "of the file"]);

    let mut as_matroska = webm_job(dir.path(), &source);
    as_matroska.output = dir.path().join("out.mkv");
    as_matroska.webm = false;
    assert_eq!(run(&as_matroska).unwrap(), Vec::<String>::new());
    let kept = chapter_ids(&as_matroska);
    assert!(kept.contains(&CHAPTER_FLAG_HIDDEN) && kept.contains(&CHAPTER_TRACK_UID));
    assert_eq!(
        comments(&as_matroska),
        ["of the audio", "of the chapter", "of the file"]
    );
}

/// Chapters and a tag that read as far as a Matroska output needs them,
/// and not as far as WebM's elements go: a name and a SimpleTag whose
/// child says it has more bytes than follow. A WebM output leaves each out
/// with a warning, as a Matroska output leaves out what it cannot read,
/// and the job writes its file. Chapters that keep nothing of what WebM
/// has are left out without a word
#[test]
fn a_webm_output_leaves_out_chapters_and_a_tag_that_do_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let atom = |display: Element| {
        let fields = vec![
            Element::uint(CHAPTER_UID, 71),
            Element::uint(CHAPTER_TIME_START, 0),
            display,
        ];
        let edition = vec![Element::Master(id::CHAPTER_ATOM, fields)];
        Element::Master(
            id::CHAPTERS,
            vec![Element::Master(id::EDITION_ENTRY, edition)],
        )
    };
    // a ChapString and a TagName of ten bytes, of which fewer follow
    let cut_name = Element::Data(CHAPTER_DISPLAY, vec![0x85, 0x8A, b'a']);
    let cut_tag = Element::Master(
        id::TAG,
        vec![
            Element::Master(id::TARGETS, Vec::new()),
            Element::Data(id::SIMPLE_TAG, vec![0x45, 0xA3, 0x8A, b'a', b'b']),
        ],
    );
    let sound = tag(Vec::new(), &[("COMMENT", "of the file")]);
    let blocks = vec![simple_block(1, 0, b"v0"), simple_block(2, 0, b"a0")];
    let source = matroska(vec![
        info_at(1_000_000),
        tracks(),
        atom(cut_name),
        Element::Master(id::TAGS, vec![cut_tag, sound]),
        cluster(0, blocks.clone()),
    ]);

    let job = webm_job(dir.path(), &source);
    let warnings = run(&job).unwrap();
    let starts: Vec<&str> = (warnings.iter())
        .filter_map(|warning| warning.split(": ").next())
        .collect();
    assert_eq!(
        starts,
        [
            "the source's chapters do not read, and are left out",
            "a tag of the source does not read, and is left out",
        ]
    );
    assert!(output(&job).chapters().is_none());
    assert_eq!(comments(&job), ["of the file"]);

    // an edition that is ordered, and has nothing else
    let ordered = vec![Element::uint(EDITION_FLAG_ORDERED, 1)];
    let hollow = Element::Master(
        id::CHAPTERS,
        vec![Element::Master(id::EDITION_ENTRY, ordered)],
    );
    let source = matroska(vec![
        info_at(1_000_000),
        tracks(),
        hollow,
        cluster(0, blocks),
    ]);
    let job = webm_job(dir.path(), &source);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert!(output(&job).chapters().is_none());
}

/// A WebM input is written as a WebM file like any Matroska file, and as a
/// Matroska file where the job asks for one
#[test]
fn a_webm_input_goes_into_either_kind_of_file() {
    let dir = tempfile::tempdir().unwrap();
    let blocks = vec![simple_block(1, 0, b"v0"), simple_block(2, 0, b"a0")];
    let segment = vec![info_at(1_000_000), tracks(), cluster(0, blocks)];
    let source: Vec<u8> = [
        ebml_header("webm", 4, 8),
        Element::Wide(id::SEGMENT, segment),
    ]
    .iter()
    .flat_map(Element::bytes)
    .collect();

    let job = webm_job(dir.path(), &source);
    assert_eq!(run(&job).unwrap(), Vec::<String>::new());
    assert_eq!(output(&job).doc_type(), DocType::WebM);
    assert_eq!(packets(&job), [packet(1, 0, b"v0"), packet(2, 0, b"a0")]);

    let mut as_matroska = webm_job(dir.path(), &source);
    as_matroska.output = dir.path().join("out.mkv");
    as_matroska.webm = false;
    assert_eq!(run(&as_matroska).unwrap(), Vec::<String>::new());
    assert_eq!(output(&as_matroska).doc_type(), DocType::Matroska);
}
