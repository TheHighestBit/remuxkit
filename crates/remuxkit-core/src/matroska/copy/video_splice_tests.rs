use std::fs;

use super::tests::{
    copied_with_an_encode_of, described_tracks, info, info_at, kept, room, segment, uid,
};
use super::*;
use crate::matroska::tracks::SplicedTrack;
use crate::testing::{Element, cluster, matroska, simple_block, track_entry};

/// The source number of the video track of `described_tracks`
const VIDEO: u64 = 1;

/// The edits that replace the video track with track 1 of its encode.
/// The output keeps tracks 2 and 3 after it
fn replacing_the_video() -> CopyEdits {
    let spliced = SplicedTrack {
        from: VIDEO,
        number: 1,
        uid: Some(uid(VIDEO)),
        derived: false,
    };
    let mut edits = kept(&[2, 3], &[]);
    edits.tracks.insert(0, OutputTrack::Spliced(spliced));

    edits
}

/// An encoded stream at 1 ms a tick: one HEVC track, then a cluster with
/// a block at each of `times`, in that order. A block's frame is its time
/// as text, after an `e`
fn encoded_video(times: &[i16]) -> Vec<u8> {
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let fields = vec![
        Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
        Element::uint(id::TRACK_TYPE, 1),
    ];
    let blocks = times
        .iter()
        .map(|&time| simple_block(1, time, format!("e{time}").as_bytes()));

    matroska(vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![track_entry(1, 999, fields)]),
        cluster(0, blocks.collect()),
    ])
}

/// Each cluster of `file` in file order, as its Timestamp and then its
/// blocks. A block is written as its track, its frame and its timecode:
/// `1:e40@40`
fn clusters_as_text(file: &[u8]) -> Vec<String> {
    let mut clusters = Vec::new();
    for element in children(segment(file)).unwrap() {
        if element.header.id != id::CLUSTER {
            continue;
        }

        let fields = children(element.data).unwrap();
        let timestamp = uint_child(&fields, id::TIMESTAMP).unwrap().unwrap();
        let mut text = format!("{timestamp} |");
        for field in fields {
            if matches!(field.header.id, id::SIMPLE_BLOCK | id::BLOCK_GROUP) {
                let data = block_data(&field).unwrap();
                let head = block_head(data).unwrap();
                let frame = String::from_utf8_lossy(&data[head.length..]);
                text.push_str(&format!(" {}:{frame}@{}", head.track, head.timecode));
            }
        }

        clusters.push(text);
    }

    clusters
}

/// The clusters of the copy of `input` with `stream` as the encode of its
/// video track, in the form `clusters_as_text` gives
fn clusters_with_the_encoded_video(input: &[u8], stream: &[u8]) -> Vec<String> {
    let copied = copied_with_an_encode_of(input, replacing_the_video(), VIDEO, stream);

    clusters_as_text(&copied.unwrap().bytes)
}

#[test]
fn a_block_shown_after_its_cluster_ends_stays_before_the_blocks_that_follow_it() {
    // the audio the output keeps, and the video the encode replaces
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        cluster(
            0,
            vec![
                simple_block(1, 0, b"v0"),
                simple_block(2, 0, b"a0"),
                simple_block(2, 80, b"a80"),
            ],
        ),
        cluster(
            160,
            vec![simple_block(1, 0, b"v160"), simple_block(2, 5, b"a165")],
        ),
    ]);
    // each P-frame comes before the three B-frames that are shown before
    // it. The stream ends with fewer than 16 blocks waiting
    let stream = encoded_video(&[0, 160, 40, 80, 120, 320, 200, 240, 280]);

    // the frame at 160 ms is placed at 40 ms, the earliest time among the
    // frames that follow it. No block has a negative timecode. The
    // track's blocks keep the order the encode returned them in. No
    // cluster is added
    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e160@160 1:e40@40 2:a80@80 1:e80@80 1:e120@120",
        "160 | 2:a165@5 1:e320@160 1:e200@40 1:e240@80 1:e280@120",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}

#[test]
fn a_cluster_waits_until_a_video_block_is_placed_at_or_past_its_end() {
    let both = |timestamp| {
        cluster(
            timestamp,
            vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a")],
        )
    };
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        both(0),
        both(1000),
        both(2000),
    ]);
    let dir = tempfile::tempdir().unwrap();
    let (from, to) = (dir.path().join("in.mkv"), dir.path().join("out.mkv"));
    fs::write(&from, &input).unwrap();
    let mut copier = Copier::open(&from, &to, replacing_the_video()).unwrap();
    assert_eq!(copier.next().unwrap(), None);
    let held = |copier: &mut Copier| {
        copier.flush().unwrap();
        copier.held.len()
    };
    // a frame every 40 ms, returned in the order they are shown
    let splice = |copier: &mut Copier, frame: u64| {
        let block = EncodedBlock {
            track: 1,
            ticks: 40 * frame,
            timestamp_scale: 1_000_000,
            element: simple_block(1, 0, b"e").bytes(),
        };
        copier.splice(VIDEO, block).unwrap();
    };

    // frame 25 is the one at 1000 ms. A frame is placed once 16 frames
    // have followed it
    for frame in 0..=40 {
        splice(&mut copier, frame);
    }

    assert_eq!(held(&mut copier), 3, "frame 24 is the last one placed");
    splice(&mut copier, 41);
    assert_eq!(held(&mut copier), 2, "frame 25 is placed");

    // the end of the stream places the frames that still wait
    copier.note_encode_ended(VIDEO).unwrap();
    assert_eq!(held(&mut copier), 0);
}

#[test]
fn a_block_goes_into_the_latest_cluster_in_file_order_when_timestamps_go_back() {
    let audio = |timestamp, frame: &[u8]| cluster(timestamp, vec![simple_block(2, 0, frame)]);
    let input = matroska(vec![
        info(),
        room(),
        described_tracks(),
        cluster(0, vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a0")]),
        audio(1000, b"a1000"),
        audio(900, b"a900"),
        audio(2000, b"a2000"),
    ]);
    let stream = encoded_video(&[0, 400, 800, 950, 1200, 1600, 2000]);

    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e400@400 1:e800@800",
        "1000 | 2:a1000@0",
        "900 | 2:a900@0 1:e950@50 1:e1200@300 1:e1600@700",
        "2000 | 2:a2000@0 1:e2000@0",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}

#[test]
fn a_block_out_of_reach_of_its_cluster_gets_a_cluster_at_its_placement_time() {
    // at 0.1 ms a tick a block's 16 bits reach 3.2 s, and the clusters
    // are 5 s apart
    let input = matroska(vec![
        info_at(100_000),
        room(),
        described_tracks(),
        cluster(0, vec![simple_block(1, 0, b"v"), simple_block(2, 0, b"a0")]),
        cluster(50_000, vec![simple_block(2, 0, b"a5000")]),
    ]);
    // the frame at 4080 ms comes before the one at 4040 ms
    let stream = encoded_video(&[0, 2000, 4000, 4080, 4040]);

    let expected = [
        "0 | 2:a0@0 1:e0@0 1:e2000@20000",
        "40000 | 1:e4000@0 1:e4080@800 1:e4040@400",
        "50000 | 2:a5000@0",
    ];
    assert_eq!(clusters_with_the_encoded_video(&input, &stream), expected);
}
