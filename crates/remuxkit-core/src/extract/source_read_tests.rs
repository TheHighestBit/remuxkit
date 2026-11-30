//! What an extraction owes its caller while it reads a Matroska file: a
//! cancel that is heard, a progress that is told, and a track named as the
//! caller names it

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;

use muxkit::id;

use super::test_streams::entry;
use super::{ExtractError, SourceExtraction, TrackExtraction, TrackFile, extract};
use crate::testing::{Element, cluster, matroska, simple_block};

/// A subtitle track of one line at the start of a file of 4000 clusters of
/// audio, as a film's forced subtitles lie in it
fn sparse_track_file() -> Vec<u8> {
    let mut segment = vec![
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        ),
        Element::Master(
            id::TRACKS,
            vec![
                entry(1, 17, "S_TEXT/UTF8", Vec::new()),
                entry(2, 2, "A_AC3", Vec::new()),
            ],
        ),
    ];
    for n in 0..4000u64 {
        let mut blocks = vec![simple_block(2, 0, &[7; 200])];
        if n == 0 {
            blocks.push(simple_block(1, 0, b"the one line"));
        }
        segment.push(cluster(n * 32, blocks));
    }
    matroska(segment)
}

fn extraction_of_track_1(dir: &std::path::Path) -> SourceExtraction {
    let source = dir.join("in.mkv");
    std::fs::write(&source, sparse_track_file()).unwrap();
    SourceExtraction {
        source,
        tracks: vec![TrackExtraction {
            number: 1,
            label: "0".to_owned(),
            path: dir.join("out.srt"),
            file: TrackFile::OfCodec,
        }],
        ..SourceExtraction::default()
    }
}

/// A film as remuxkit's muxer writes it: a video frame of 4 KB every 40 ms
/// on track 1 and a line of subtitles every two seconds on track 2, for a
/// minute. Its Cues list each line, and its statistics count them
fn muxed_film() -> Vec<u8> {
    use std::io::Cursor;
    use std::time::Duration;

    use muxkit::{Head, Muxer, MuxerOptions, Packet, TrackEntry};

    let of_entry = |element: Element| TrackEntry::from_source(&element.data()).unwrap();
    let mut head = Head::new(MuxerOptions::new(crate::APP));
    let video = head.add_track(of_entry(entry(1, 1, "V_MPEG4/ISO/AVC", Vec::new())));
    let lines = head.add_track(of_entry(entry(2, 17, "S_TEXT/UTF8", Vec::new())));
    let (video, lines) = (video.unwrap(), lines.unwrap());
    let mut muxer = Muxer::start(Cursor::new(Vec::new()), head).unwrap();
    let picture = [7u8; 4000];
    for millis in (0..60_000u64).step_by(40) {
        let at = Duration::from_millis(millis);
        let mut frame = Packet::new(at, &picture);
        frame.keyframe = millis % 1000 == 0;
        muxer.write(video, &frame).unwrap();
        if millis % 2000 == 400 {
            let text = format!("line at {millis}");
            let mut line = Packet::new(at, text.as_bytes());
            line.keyframe = true;
            line.duration = Some(Duration::from_secs(1));
            line.keep_duration = true;
            muxer.write(lines, &line).unwrap();
        }
    }

    muxer.finish().unwrap().output.into_inner()
}

/// `film` with the name of each statistics tag that counts frames changed,
/// so that nothing tells how many lines its cue points have to list
fn uncounted(film: &[u8]) -> Vec<u8> {
    let name = b"NUMBER_OF_FRAMES";
    let mut uncounted = film.to_vec();
    let mut at = 0;
    while let Some(found) = uncounted[at..].windows(name.len()).position(|b| b == name) {
        uncounted[at + found] = b'X';
        at += found + name.len();
    }
    assert_ne!(uncounted, film);

    uncounted
}

/// The file the extraction of the subtitle track of `source` writes, and
/// its warnings
fn extracted_lines(source: &[u8]) -> (String, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("in.mkv");
    std::fs::write(&path, source).unwrap();
    let extraction = SourceExtraction {
        source: path,
        tracks: vec![TrackExtraction {
            number: 2,
            label: "1".to_owned(),
            path: dir.path().join("out.srt"),
            file: TrackFile::OfCodec,
        }],
        ..SourceExtraction::default()
    };
    let mut told = Vec::new();
    let warnings = extract(
        &extraction,
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    );
    assert_eq!(told.last(), Some(&1.0));

    let written = std::fs::read_to_string(dir.path().join("out.srt")).unwrap();
    (written, warnings.unwrap())
}

/// A subtitle track whose blocks the file's cue points list is read by
/// them, and its file is the one the read of every cluster writes. The
/// same film without its statistics, which tell how many lines the cue
/// points have to list, is read cluster by cluster
#[test]
fn subtitles_read_by_their_cue_points_are_written_as_by_the_walk() {
    let film = muxed_film();
    let (by_cues, warnings) = extracted_lines(&film);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(
        extracted_lines(&uncounted(&film)),
        (by_cues.clone(), Vec::new())
    );
    assert_eq!(by_cues.matches(" --> ").count(), 30);
    assert!(by_cues.contains("00:00:58,400 --> 00:00:59,400"));
    assert!(by_cues.contains("line at 58400"));
}

/// The read by the cue points goes to the lines and reads nothing of the
/// video: damage in a video frame, which the read of every cluster meets
/// and warns of, is nothing it comes by
#[test]
fn subtitles_read_by_their_cue_points_meet_nothing_of_the_other_tracks() {
    let mut film = muxed_film();
    // the last video frame is a SimpleBlock of 4004 bytes, and gets a size
    // no block has
    let picture = [7u8; 4000];
    let frame = film
        .windows(picture.len())
        .rposition(|bytes| bytes == picture);
    let frame = frame.unwrap();
    assert_eq!(film[frame - 7], 0xA3, "a SimpleBlock in track 1");
    film[frame - 6..frame - 4].copy_from_slice(&[0x7F, 0xFF]);

    let (by_cues, warnings) = extracted_lines(&film);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(by_cues.matches(" --> ").count(), 30);

    let (walked, warnings) = extracted_lines(&uncounted(&film));
    assert_eq!(walked, by_cues);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

/// Cue points may be wrong where the count of them is right: a file that
/// was edited in place can keep stale ones. The lines are whole all the
/// same, so the extraction reads the file again cluster by cluster, and
/// writes what it writes of a file without cue points
#[test]
fn cue_points_that_lead_astray_leave_the_extraction_to_the_read_of_every_cluster() {
    let film = muxed_film();
    let astray = muxkit::testing::with_a_cue_point_astray(&film, 2);

    let (written, warnings) = extracted_lines(&astray);
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(written, extracted_lines(&uncounted(&film)).0);
    assert_eq!(written.matches(" --> ").count(), 30);
}

/// A cancel has to stop the read of a track whose blocks are few: the
/// reader gives no packet while it passes over the other tracks' blocks
#[test]
fn an_extraction_of_a_track_of_few_blocks_can_be_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let extraction = extraction_of_track_1(dir.path());
    let cancel = AtomicBool::new(false);
    let result = extract(
        &extraction,
        &mut |share| {
            if share >= 0.1 {
                cancel.store(true, Relaxed);
            }
        },
        &cancel,
    );
    assert!(
        matches!(result, Err(ExtractError::Cancelled)),
        "cancelled at a tenth of the file, and ended {result:?}"
    );
}

/// The progress follows the read of the file, not the blocks of the tracks
/// that are written. It never goes back, ends at the whole, and takes no
/// step of more than a fifth of this file
#[test]
fn an_extraction_of_a_track_of_few_blocks_tells_its_progress() {
    let dir = tempfile::tempdir().unwrap();
    let extraction = extraction_of_track_1(dir.path());
    let mut told = vec![0.0];
    extract(
        &extraction,
        &mut |share| told.push(share),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(told.last(), Some(&1.0));
    for step in told.windows(2) {
        assert!(step[0] <= step[1], "back from {} to {}", step[0], step[1]);
        assert!(step[1] - step[0] <= 0.2, "a step of {step:?} in {told:?}");
    }
}

/// A message names a track as the caller labels it: `0` here, the track's
/// id in the job, where its TrackNumber is 1
#[test]
fn a_frame_that_does_not_inflate_names_its_track_by_its_label() {
    let zlib = super::test_streams::compressed(1, 0, &[]);
    let segment = vec![
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        ),
        Element::Master(id::TRACKS, vec![entry(1, 17, "S_TEXT/UTF8", vec![zlib])]),
        cluster(0, vec![simple_block(1, 0, b"not a zlib stream")]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    std::fs::write(&source, matroska(segment)).unwrap();
    let extraction = SourceExtraction {
        source,
        tracks: vec![TrackExtraction {
            number: 1,
            label: "0".to_owned(),
            path: dir.path().join("out.srt"),
            file: TrackFile::OfCodec,
        }],
        ..SourceExtraction::default()
    };
    let error = extract(&extraction, &mut |_| {}, &AtomicBool::new(false)).unwrap_err();
    assert!(
        matches!(&error, ExtractError::Track { track, .. } if track == "0"),
        "{error:?}"
    );
    assert!(error.to_string().starts_with("track 0 "), "{error}");
}

/// One entry that does not read costs that track, not the file: the track
/// ahead of it is extracted, and the one that is lost is said to be lost to
/// the damage, not to be missing from the file
#[test]
fn an_entry_that_does_not_read_costs_its_track_alone_and_says_why() {
    let first = entry(1, 17, "S_TEXT/UTF8", Vec::new()).bytes();
    let mut second = entry(2, 2, "A_AC3", Vec::new()).bytes();
    // the second entry says it has one byte more than Tracks holds
    assert_eq!(second[0], 0xAE);
    second[1] += 1;
    let segment = vec![
        Element::Master(
            id::INFO,
            vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)],
        ),
        Element::Data(id::TRACKS, [first, second].concat()),
        cluster(0, vec![simple_block(1, 0, b"the one line")]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    std::fs::write(&source, matroska(segment)).unwrap();
    let of_track = |number: u64, name: &str| SourceExtraction {
        source: source.clone(),
        tracks: vec![TrackExtraction {
            number,
            label: (number - 1).to_string(),
            path: dir.path().join(name),
            file: TrackFile::OfCodec,
        }],
        ..SourceExtraction::default()
    };

    extract(
        &of_track(1, "out.srt"),
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let written = std::fs::read_to_string(dir.path().join("out.srt")).unwrap();
    assert!(written.contains("the one line"), "{written}");

    let lost = extract(
        &of_track(2, "out.ac3"),
        &mut |_| {},
        &AtomicBool::new(false),
    );
    let lost = lost.unwrap_err().to_string();
    assert!(
        lost.starts_with("track 1 is not among the tracks that read"),
        "{lost}"
    );
    assert!(!dir.path().join("out.ac3").exists());
}
