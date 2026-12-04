//! mkvmerge's count of a Vorbis stream's packets in an Ogg file. The packets
//! are those of the fixture `piped-ogg/clicks.ogg`: 44.1 kHz, blocks of 256
//! and 2048 samples, short ones at each click (`tests/fixtures/README.md`)

use std::path::Path;

use super::vorbis_times::VorbisTimes;
use crate::probe::first_packets_of_file;
use crate::vorbis_headers::VorbisHeaders;

/// `packets` in Xiph lacing: their count less 1, then the size of each
/// but the last in bytes of 255 and one less, then the packets
pub(super) fn xiph_laced(packets: &[Vec<u8>]) -> Vec<u8> {
    let mut laced = vec![packets.len() as u8 - 1];
    for packet in &packets[..packets.len() - 1] {
        laced.extend(std::iter::repeat_n(255, packet.len() / 255));
        laced.push((packet.len() % 255) as u8);
    }
    laced.extend(packets.concat());
    laced
}

/// The fixture's Vorbis stream: its headers, and each audio packet with its
/// block size
pub(super) fn clicks() -> (Box<VorbisHeaders>, Vec<(Vec<u8>, u64)>) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/piped-ogg/clicks.ogg");

    vorbis_stream(&path)
}

/// The Vorbis stream of the Ogg file at `path`: its headers, and each audio
/// packet with its block size
pub(super) fn vorbis_stream(path: &Path) -> (Box<VorbisHeaders>, Vec<(Vec<u8>, u64)>) {
    let mut packets = first_packets_of_file(path, |_| true).unwrap();
    let audio = packets.split_off(3);
    let headers = VorbisHeaders::parse(&xiph_laced(&packets)).unwrap();
    let audio = audio.into_iter().map(|packet| {
        let block = headers.block_size(&packet).unwrap();
        (packet, block)
    });
    let audio = audio.collect();

    (Box::new(headers), audio)
}

/// mkvmerge's count of `blocks`: packet 0 lasts a quarter of its block,
/// each later packet a quarter of its block and of the block before it
pub(super) fn mkvmerge_samples(blocks: &[u64]) -> Vec<u64> {
    let mut samples = vec![blocks[0] / 4];
    samples.extend(blocks.windows(2).map(|pair| (pair[0] + pair[1]) / 4));
    samples
}

/// The stream holds short and long blocks, a short one first. Each
/// packet lasts as mkvmerge counts it, worked out from the block sizes:
/// packet 0 a quarter of 256, a long block after a short one 576 samples,
/// two long ones 1024
#[test]
fn a_packet_lasts_a_quarter_of_its_block_and_of_the_block_before_it() {
    let (headers, packets) = clicks();
    let blocks: Vec<u64> = packets.iter().map(|(_, block)| *block).collect();
    assert_eq!(blocks[0], 256);
    assert!(blocks.contains(&2048));
    let samples = mkvmerge_samples(&blocks);
    assert_eq!(samples[0], 64);
    assert!(samples.contains(&576) && samples.contains(&1024));
    let mut times = VorbisTimes::new(headers);
    let mut counted = Vec::new();
    for (packet, _) in &packets {
        let before = counted.iter().sum();
        counted.push(times.count(packet, before).unwrap());
    }

    assert_eq!(counted, samples);
}

/// A packet whose block size does not read fails by name
#[test]
fn a_packet_whose_block_size_does_not_read_fails() {
    let (headers, _) = clicks();
    let mut times = VorbisTimes::new(headers);

    let failed = times.count(&[0x01, 0xFF], 0);

    assert!(failed.unwrap_err().contains("block size"));
}
