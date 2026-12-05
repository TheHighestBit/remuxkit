//! The read of the stream ffmpeg writes of an encode, given by hand: the
//! entries and the packets it gives and when it fails. And the arguments of
//! an encode the mux reads

use std::ffi::OsString;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use muxkit::{PacketBuf, TrackEntry, id};

use super::Source;
use super::encoded::{EncodedRead, with_short_clusters};
use super::encoded_tests::{ENCODED_UID, KEPT_UID, encoding, job, track};
use crate::backends::ffmpeg::fed_encode::{EncodeRun, Returned};
use crate::probe::TrackKind;
use crate::testing;

/// The read of an encode that `returned` gives by hand, whose output
/// keeps the encode's track 1 as its track 2
fn read_by_hand(dir: &Path) -> (EncodedRead<'static>, mpsc::Sender<Returned>) {
    let input = dir.join("in.mkv");
    let run = EncodeRun {
        label: "audio #1".to_owned(),
        kind: TrackKind::Audio,
        args: Vec::new(),
        log_tracks: Vec::new(),
        rewrap: None,
        encoder: None,
        decoded: None,
    };
    let job = job(
        dir,
        vec![Source::Matroska(input.clone()), encoding(0, 2, &input, run)],
        vec![track(0, 1, "0", KEPT_UID), track(1, 1, "1", ENCODED_UID)],
    );
    let Source::Encoded(encoding) = &job.sources[1] else {
        unreachable!()
    };
    let mut read = EncodedRead::new(&job, 1, encoding, 0);
    read.number_track(1, 2);
    let (send, returned) = mpsc::channel();
    let fed = TrackEntry::from_source(&testing::track_entry(2, 9, Vec::new()).data()).unwrap();
    read.read_by_hand(returned, fed);

    (read, send)
}

/// An entry of ffmpeg's stream: an Opus track numbered `number`
fn opus_entry(number: u64) -> TrackEntry {
    let fields = vec![
        testing::Element::uint(id::TRACK_TYPE, 2),
        testing::Element::Data(id::CODEC_ID, b"A_OPUS".to_vec()),
    ];

    TrackEntry::from_source(&testing::track_entry(number, 77, fields).data()).unwrap()
}

/// A packet of `frame` at `millis`
fn packet_at(millis: u64, frame: &[u8]) -> PacketBuf {
    let mut packet = PacketBuf::default();
    packet.hold(&muxkit::Packet::new(Duration::from_millis(millis), frame));

    packet
}

/// The read gives ffmpeg's packets in its order, each at its own time, and
/// the entry of the track ahead of them, under the output's number and UID
#[test]
fn an_encodes_read_gives_its_entry_then_its_packets_in_ffmpegs_order() {
    let dir = tempfile::tempdir().unwrap();
    let (mut read, send) = read_by_hand(dir.path());
    send.send(Returned::Entries(vec![opus_entry(1)])).unwrap();
    send.send(Returned::Packet(1, packet_at(20, b"b"))).unwrap();
    send.send(Returned::Packet(1, packet_at(0, b"a"))).unwrap();
    read.take_returned().unwrap();

    let late = read.take_late_entries();
    let [(place, entry)] = &late[..] else {
        panic!("one entry: {late:?}");
    };
    assert_eq!((*place, entry.number()), (1, Some(2)));
    assert_eq!(
        entry.child(id::TRACK_UID),
        Some(&ENCODED_UID.to_be_bytes()[6..])
    );
    assert_eq!(read.next_time(), Some(Duration::from_millis(20)));
    assert_eq!(read.next_track(), Some(1));
    let (number, packet) = read.next_packet().unwrap();
    assert_eq!((number, packet.frames.only()), (1, Some(&b"b"[..])));
    let (_, packet) = read.next_packet().unwrap();
    assert_eq!(packet.time, Duration::ZERO);
    assert!(!read.is_done());

    drop(send);
    read.take_returned().unwrap();
    assert!(read.is_done());
}

/// A packet that comes ahead of its track's entry, or of a track the
/// output does not take, fails the read. So does a stream that has no
/// entry of the kept track
#[test]
fn an_encodes_read_fails_at_a_stream_that_does_not_fit_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let message = |items: Vec<Returned>| {
        let (mut read, send) = read_by_hand(dir.path());
        items.into_iter().for_each(|item| send.send(item).unwrap());
        drop(send);
        read.take_returned().unwrap_err().to_string()
    };

    assert_eq!(
        message(vec![Returned::Packet(1, packet_at(0, b"a"))]),
        "the encode of audio #1 wrote a packet of its track 1 ahead of the track's entry"
    );
    assert_eq!(
        message(vec![
            Returned::Entries(vec![opus_entry(1), opus_entry(2)]),
            Returned::Packet(2, packet_at(0, b"a")),
        ]),
        "the encode of audio #1 wrote a packet of its track 2, which the output does not take"
    );
    assert_eq!(
        message(vec![Returned::Entries(vec![opus_entry(2)])]),
        "the encode of audio #1 wrote no track 1"
    );
    assert_eq!(message(vec![]), "the encode of audio #1 wrote no track 1");
}

/// ffmpeg's Matroska clusters on the encode's pipe are held to a block
/// each. Other arguments are kept as they are
#[test]
fn an_encode_on_a_pipe_writes_short_clusters() {
    let args = |line: &str| -> Vec<OsString> { line.split(' ').map(Into::into).collect() };

    assert_eq!(
        with_short_clusters(&args("-i pipe:0 -map 0:0 -c:a flac -f matroska pipe:1")),
        args("-i pipe:0 -map 0:0 -c:a flac -cluster_time_limit 1 -f matroska pipe:1")
    );
    let nut = args("-i pipe:0 -map 0:0 -f nut pipe:1");
    assert_eq!(with_short_clusters(&nut), nut);
}
