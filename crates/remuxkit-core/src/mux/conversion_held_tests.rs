//! The packets of a read that wait for the frames a conversion holds. A
//! pass that writes metadata files into HEVC frames holds the frames since
//! the last IRAP access unit until it knows their places in display order.
//! Every packet the read gives meanwhile waits, and counts against the
//! mux's bound. The bounds a test sets are worked out by hand from the
//! bytes of the film's blocks

use muxkit::id;

use super::conversion_tests::{
    AUD, IDR, PPS, RPU_TYPE, SPS, TRAIL, VPS, converted_at, removing_dolby_vision, run_converting,
    units_of, writing_rpus, written,
};
use super::tests::{job, kept, run};
use super::{Mux, MuxError};
use crate::dovi::{NalBuf, StreamFormat};
use crate::testing::av1::rpu_of_more_than_512_bytes;
use crate::testing::{
    Element, block_group, cluster, hevc_frame, hvcc, matroska, rpu_file_of, rpu_nal, simple_block,
    track_entry,
};

/// The bytes of each audio block of `film`
const SOUND_BYTES: u64 = 100;

/// The bytes of each frame of `film`: a delimiter, a slice and the RPU of
/// profile 7, each behind a length of four bytes
fn frame_bytes() -> u64 {
    let rpu = rpu_nal("transformers");

    (4 + AUD.len() + 4 + IDR.len() + 4 + rpu.len()) as u64
}

/// A film of an HEVC track 1 and an audio track 2, at ticks of a
/// millisecond. Its video has `groups` groups of four frames, each shown as
/// 0, 3, 1, 2: 0, 120, 40, 80 ms, then 160 ms on. Each frame holds a
/// delimiter, a slice and the RPU of profile 7. The first frame of a group
/// is an IDR. With `more`, each frame's block is a BlockGroup with a
/// BlockMore of BlockAddID 2 of that many bytes. An audio block of
/// `SOUND_BYTES` follows each frame at its time. `sound_after` more audio
/// blocks follow the video's end, one each 40 ms
fn film(groups: u64, more: Option<usize>, sound_after: u64) -> Vec<u8> {
    let rpu = rpu_nal("transformers");
    let video = track_entry(
        1,
        201,
        vec![
            Element::uint(id::TRACK_TYPE, 1),
            Element::Data(id::CODEC_ID, b"V_MPEGH/ISO/HEVC".to_vec()),
            Element::Data(id::CODEC_PRIVATE, hvcc(&[VPS, SPS, PPS])),
        ],
    );
    let audio = track_entry(
        2,
        202,
        vec![
            Element::uint(id::TRACK_TYPE, 2),
            Element::Data(id::CODEC_ID, b"A_AC3".to_vec()),
        ],
    );
    let info = vec![Element::uint(id::TIMESTAMP_SCALE, 1_000_000)];
    let mut segment = vec![
        Element::Master(id::INFO, info),
        Element::Master(id::TRACKS, vec![video, audio]),
    ];
    let sound = [0x5A; SOUND_BYTES as usize];
    let additions = |bytes: usize| {
        let fields = vec![
            Element::uint(id::BLOCK_ADD_ID, 2),
            Element::Data(id::BLOCK_ADDITIONAL, vec![0xA5; bytes]),
        ];
        Element::Master(
            id::BLOCK_ADDITIONS,
            vec![Element::Master(id::BLOCK_MORE, fields)],
        )
    };

    for group in 0..groups {
        let mut blocks = Vec::new();
        for (place, timecode) in [0i16, 120, 40, 80].into_iter().enumerate() {
            let slice = if place == 0 { IDR } else { TRAIL };
            let frame = hevc_frame(&[AUD, slice, &rpu]);
            blocks.push(match more {
                Some(bytes) => block_group(1, timecode, &frame, vec![additions(bytes)]),
                None => simple_block(1, timecode, &frame),
            });
            blocks.push(simple_block(2, timecode, &sound));
        }
        segment.push(cluster(group * 160, blocks));
    }
    // the sound after the video, in clusters of a second
    let end = groups * 160;
    for second in 0..sound_after.div_ceil(25) {
        let blocks = (0..25.min(sound_after - second * 25))
            .map(|n| simple_block(2, n as i16 * 40, &sound))
            .collect();
        segment.push(cluster(end + second * 1000, blocks));
    }

    matroska(segment)
}

/// The job that keeps both tracks of `film`, written into `dir`, with its
/// video converted by an RPU file of an entry for each of its frames. The
/// video is named V
fn writing_an_rpu_file(dir: &std::path::Path, film: &[u8], frames: u64) -> (Mux, Vec<NalBuf>) {
    let mut job = job(dir, film);
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    job.tracks[0].label = "V".to_owned();
    let rpus: Vec<NalBuf> = (0..frames as usize)
        .map(rpu_of_more_than_512_bytes)
        .collect();
    let rpu_file = dir.join("in.bin");
    std::fs::write(&rpu_file, rpu_file_of(&rpus)).unwrap();
    job.tracks[0].conversion = Some(writing_rpus(job.input(), &rpu_file));

    (job, rpus)
}

/// A held track that ends long before its file's other track gives its
/// last group back at its last frame, the last one its RPU file holds an
/// entry for. The sound read after the video waits for nothing, so a bound
/// of two groups' bytes holds the job. Each frame holds the file's entry of
/// its place in display order
#[test]
fn a_held_track_that_ends_long_before_its_file_gives_its_last_group_at_its_last_frame() {
    let dir = tempfile::tempdir().unwrap();
    // ten seconds of sound after the video
    let (mut job, rpus) = writing_an_rpu_file(dir.path(), &film(2, None, 250), 8);
    let group = 4 * frame_bytes() + 4 * SOUND_BYTES;
    job.most_held_bytes = 2 * group;
    run(&job).unwrap();

    let packets = written(&job.output);
    let entries: Vec<usize> = (packets.iter().filter(|packet| packet.track == 1))
        .map(|packet| {
            let units = units_of(&packet.frame);
            let rpu = units.into_iter().find(|unit| unit[0] >> 1 == RPU_TYPE);
            let place = rpus.iter().position(|entry| Some(entry) == rpu.as_ref());
            place.expect("an entry of the file")
        })
        .collect();
    assert_eq!(entries, [0, 3, 1, 2, 4, 7, 5, 6]);
    let sound = packets.iter().filter(|packet| packet.track == 2).count();
    assert_eq!(sound, 8 + 250);
}

/// The BlockAdditionals of the packets that wait count against the bound,
/// beside their frames. A group of frames that each carry a BlockMore of
/// four frames' bytes overruns a bound of two groups' frames and sound,
/// and the job fails and names the converted track. A bound of two groups'
/// frames, BlockAdditionals and sound holds them
#[test]
fn the_blockadditionals_of_the_packets_that_wait_count_against_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let more = 4 * frame_bytes();
    let (mut job, _) = writing_an_rpu_file(dir.path(), &film(4, Some(more as usize), 0), 16);
    let group = 4 * frame_bytes() + 4 * SOUND_BYTES;

    job.most_held_bytes = 2 * group;
    match run(&job) {
        Err(MuxError::Failed(reason)) => assert!(reason.contains("track V"), "{reason}"),
        other => panic!("{other:?}"),
    }
    job.most_held_bytes = 2 * (group + 4 * more);
    run(&job).unwrap();
}

/// The bytes of the packets that went out count no longer against the
/// bound. At the most, a group of four frames and their sound waits, and
/// the next group's IDR with them. So forty groups go through under a
/// bound of those bytes and one audio block's more
#[test]
fn the_packets_that_went_out_count_no_longer_against_the_bound() {
    let dir = tempfile::tempdir().unwrap();
    let (mut job, _) = writing_an_rpu_file(dir.path(), &film(40, None, 0), 160);
    let group = 4 * frame_bytes() + 4 * SOUND_BYTES;
    job.most_held_bytes = group + frame_bytes() + SOUND_BYTES;

    run(&job).unwrap();
    let video = written(&job.output).into_iter().filter(|p| p.track == 1);
    assert_eq!(video.count(), 160);
}

/// An HEVC pass that writes no metadata file gives each frame back as it
/// takes it. No packet waits for it, so a bound of one byte holds the job
#[test]
fn a_pass_that_writes_no_metadata_file_holds_no_packet() {
    let dir = tempfile::tempdir().unwrap();
    let mut job = job(dir.path(), &film(2, None, 0));
    job.tracks = vec![kept(1, 201), kept(2, 202)];
    job.most_held_bytes = 1;
    let removing = removing_dolby_vision(job.input(), StreamFormat::Matroska, Some(1));

    run_converting(&job, &converted_at(0, removing)).unwrap();
    let video = written(&job.output).into_iter().filter(|p| p.track == 1);
    let rpus = video.flat_map(|packet| units_of(&packet.frame));
    assert_eq!(rpus.filter(|unit| unit[0] >> 1 == RPU_TYPE).count(), 0);
}
