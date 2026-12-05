//! Where the whole frames of a packet of sound lie, against each codec's
//! own statement of a frame's length: ATSC A/52 for AC-3 and E-AC-3,
//! ISO/IEC 11172-3 and ISO/IEC 13818-3 for MPEG audio, Dolby's MLP format
//! for TrueHD and MLP, and ETSI TS 102 114 for DTS. Each header is written
//! by hand, field by field, and each length is worked out from the fields.
//! Then the read of a pipe, which holds each packet of a file of sound alone
//! to the whole frames in it, as mkvmerge writes them

use std::time::Duration;

use bitstream_io::{BigEndian, BitWrite, BitWriter};

use super::piped_sound_tests::{
    FrameBytes, ac3_frame_bytes, assert_counted, assert_frames, dts_core_bytes, encoded_tone,
    fixture, frames_of, frames_of_stream, mpeg1_frame_bytes, sound_alone_job, truehd_unit_bytes,
    written,
};
use super::sound_frames::{FramedCodec, FramesInPacket, frames_in_packet};
use super::tests::run;
use crate::probe::FirstFrame;

/// Bytes that hold no frame of any of the codecs: no 0x0B77, no 0xFF, no
/// DTS sync word, and a first byte whose low 12 bits with the next state a
/// TrueHD unit far longer than any packet here
const NO_FRAME: &[u8] = b"no frame here, ";

/// `bytes` bytes that hold no frame
fn no_frame(bytes: usize) -> Vec<u8> {
    NO_FRAME.iter().copied().cycle().take(bytes).collect()
}

/// `header` followed by zeros to `bytes` bytes
fn padded(header: &[u8], bytes: usize) -> Vec<u8> {
    let mut frame = header.to_vec();
    frame.resize(bytes, 0);

    frame
}

/// An AC-3 syncframe of `bytes` bytes whose header states `fscod` and
/// `frmsizecod`: the sync word, crc1, the two codes in one byte, and a
/// `bsid` of 8
fn ac3_frame(fscod: u8, frmsizecod: u8, bytes: usize) -> Vec<u8> {
    let header = [0x0B, 0x77, 0, 0, fscod << 6 | frmsizecod, 8 << 3];

    padded(&header, bytes)
}

/// An E-AC-3 syncframe of `bytes` bytes whose header states `strmtyp` and
/// `frmsiz`: the sync word, the stream type, the substream's id and
/// `frmsiz` in 16 bits, then 48 kHz, six blocks, and a `bsid` of 16
fn eac3_frame(strmtyp: u8, frmsiz: u16, bytes: usize) -> Vec<u8> {
    let [high, low] = (u16::from(strmtyp) << 14 | frmsiz).to_be_bytes();
    let header = [0x0B, 0x77, high, low, 0b0011_0100, 16 << 3];

    padded(&header, bytes)
}

/// The fields of an MPEG audio header that a frame's length follows from
struct MpegHeader {
    /// 3 for MPEG-1, 2 for MPEG-2, 0 for MPEG-2.5. 1 is reserved
    version: u8,
    /// 3 for Layer I, 2 for Layer II, 1 for Layer III. 0 is reserved
    layer_bits: u8,
    bit_rate_index: u8,
    rate_index: u8,
    padding: bool,
}

/// A frame of MPEG audio of `bytes` bytes behind `header`: 11 bits of sync,
/// the version, the layer, no CRC, the bit rate, the rate, the padding,
/// and stereo
fn mpeg_frame(header: &MpegHeader, bytes: usize) -> Vec<u8> {
    let second = 0xE0 | header.version << 3 | header.layer_bits << 1 | 1;
    let third = header.bit_rate_index << 4 | header.rate_index << 2 | u8::from(header.padding) << 1;

    padded(&[0xFF, second, third, 0], bytes)
}

/// A TrueHD access unit of `words` words of 16 bits: a check nibble and the
/// length in its first 16 bits, the input timing, and the major sync
/// `major_sync` where it has one
fn truehd_unit(words: u16, major_sync: Option<[u8; 4]>) -> Vec<u8> {
    let mut header = (0xF000 | words).to_be_bytes().to_vec();
    header.extend([0x12, 0x34]);
    header.extend(major_sync.unwrap_or_default());

    padded(&header, usize::from(words) * 2)
}

const TRUEHD_MAJOR_SYNC: [u8; 4] = [0xF8, 0x72, 0x6F, 0xBA];
const MLP_MAJOR_SYNC: [u8; 4] = [0xF8, 0x72, 0x6F, 0xBB];

/// A DTS core frame whose header states `fsize`, its bytes less one: the
/// sync word, a normal frame, 31 deficit samples, no CRC, 16 blocks,
/// `FSIZE`, stereo, 48 kHz, and zeros to the frame's `fsize` + 1 bytes
fn dts_core(fsize: u16) -> Vec<u8> {
    let mut header = BitWriter::endian(Vec::new(), BigEndian);
    header.write::<32, u32>(0x7FFE_8001).unwrap();
    header.write_bit(true).unwrap();
    header.write::<5, u8>(31).unwrap();
    header.write_bit(false).unwrap();
    header.write::<7, u8>(15).unwrap();
    header.write::<14, u16>(fsize).unwrap();
    header.write::<6, u8>(2).unwrap();
    header.write::<4, u8>(13).unwrap();
    header.byte_align().unwrap();
    let header = header.into_writer();

    padded(&header, usize::from(fsize) + 1)
}

/// A DTS extension substream whose header states `fsize`, its bytes less
/// one: the sync word, 8 user bits, the substream's index, the size of the
/// header's fields, the header's bytes less one, and `fsize`. A wide header
/// states the two in 12 and 20 bits, a narrow one in 8 and 16
fn dts_extension_substream(wide: bool, fsize: u32) -> Vec<u8> {
    let mut header = BitWriter::endian(Vec::new(), BigEndian);
    header.write::<32, u32>(0x6458_2025).unwrap();
    header.write::<8, u8>(0).unwrap();
    header.write::<2, u8>(0).unwrap();
    header.write_bit(wide).unwrap();
    let (header_bits, size_bits) = if wide { (12, 20) } else { (8, 16) };
    header.write_var::<u32>(header_bits, 15).unwrap();
    header.write_var::<u32>(size_bits, fsize).unwrap();
    header.byte_align().unwrap();
    let header = header.into_writer();

    padded(&header, fsize as usize + 1)
}

/// `frame` alone is one whole frame, and three of it end to end are whole
/// frames. One byte after it is no frame
fn assert_one_frame(codec: FramedCodec, frame: &[u8], name: &str) {
    let three = frame.repeat(3);
    let with_a_byte = [frame, &[0][..]].concat();

    assert_eq!(
        frames_in_packet(codec, frame),
        FramesInPacket::Whole,
        "{name}"
    );
    assert_eq!(
        frames_in_packet(codec, &three),
        FramesInPacket::Whole,
        "{name}"
    );
    let part = FramesInPacket::Part(0..frame.len());
    assert_eq!(frames_in_packet(codec, &with_a_byte), part, "{name}");
}

/// An AC-3 frame's length is the words of ATSC A/52's table of frame sizes,
/// by `fscod` and `frmsizecod`. At 44.1 kHz an odd `frmsizecod` takes one
/// word more than the even one below it. A reserved `fscod` of 3 and a
/// `frmsizecod` past the table's 37 state no frame
#[test]
fn an_ac3_frame_lasts_the_words_its_rate_and_its_size_code_state() {
    // the words of 32, 192 and 640 kbit/s at 48, 44.1 and 32 kHz
    let cases = [
        (0, 0, 64),
        (1, 0, 69),
        (1, 1, 70),
        (2, 0, 96),
        (0, 20, 384),
        (1, 20, 417),
        (1, 21, 418),
        (2, 21, 576),
        (0, 37, 1280),
        (1, 36, 1393),
        (1, 37, 1394),
        (2, 36, 1920),
    ];
    for (fscod, frmsizecod, words) in cases {
        let frame = ac3_frame(fscod, frmsizecod, words * 2);
        let name = format!("fscod {fscod}, frmsizecod {frmsizecod}");
        assert_one_frame(FramedCodec::Ac3, &frame, &name);
    }

    for (fscod, frmsizecod) in [(3, 20), (0, 38)] {
        let frame = ac3_frame(fscod, frmsizecod, 768);
        let read = frames_in_packet(FramedCodec::Ac3, &frame);
        assert_eq!(
            read,
            FramesInPacket::NoFrame,
            "fscod {fscod}, frmsizecod {frmsizecod}"
        );
    }
}

/// An E-AC-3 syncframe is `frmsiz` + 1 words long (ATSC A/52, Annex E). A
/// packet holds an independent substream and its dependent ones. A packet
/// of a Blu-ray holds an AC-3 frame and E-AC-3 frames after it
#[test]
fn an_eac3_frame_lasts_its_frmsiz_and_a_packet_holds_each_of_its_substreams() {
    for frmsiz in [383, 255, 2047] {
        let frame = eac3_frame(0, frmsiz, (usize::from(frmsiz) + 1) * 2);
        assert_one_frame(FramedCodec::Eac3, &frame, &format!("frmsiz {frmsiz}"));
    }

    let independent = eac3_frame(0, 383, 768);
    let dependent = eac3_frame(1, 255, 512);
    let unit = [&independent[..], &dependent].concat();
    assert_eq!(
        frames_in_packet(FramedCodec::Eac3, &unit),
        FramesInPacket::Whole
    );
    let blu_ray = [ac3_frame(0, 20, 768), dependent].concat();
    assert_eq!(
        frames_in_packet(FramedCodec::Eac3, &blu_ray),
        FramesInPacket::Whole
    );
}

/// A frame of MPEG audio holds 384 samples in Layer I, 1152 in Layer II
/// and in Layer III of MPEG-1, and 576 in Layer III of MPEG-2 and MPEG-2.5.
/// Its bytes are its samples' share of the bit rate, cut to a whole byte,
/// and one more where the padding bit is set. A Layer I frame counts in
/// slots of 4 bytes. MPEG-2 halves MPEG-1's rates and MPEG-2.5 quarters
/// them
#[test]
fn an_mpeg_audio_frame_lasts_what_its_version_layer_bit_rate_rate_and_padding_give() {
    let header = |version, layer_bits, bit_rate_index, rate_index, padding| MpegHeader {
        version,
        layer_bits,
        bit_rate_index,
        rate_index,
        padding,
    };
    let cases = [
        // MPEG-1 Layer III, 128 kbit/s at 44.1 kHz: 144 × 128000 / 44100
        // = 417.96
        (3, header(3, 1, 9, 0, false), 417),
        (3, header(3, 1, 9, 0, true), 418),
        // 320 kbit/s at 48 kHz, and 32 kbit/s at 32 kHz
        (3, header(3, 1, 14, 1, false), 960),
        (3, header(3, 1, 1, 2, false), 144),
        // MPEG-1 Layer II, 192 kbit/s at 48 kHz, and 384 kbit/s at 32 kHz
        (2, header(3, 2, 10, 1, false), 576),
        (2, header(3, 2, 14, 2, false), 1728),
        // MPEG-1 Layer I, 448 kbit/s at 32 kHz: 12 × 448000 / 32000 = 168
        // slots. 32 kbit/s at 44.1 kHz: 8.7 slots
        (1, header(3, 3, 14, 2, false), 672),
        (1, header(3, 3, 14, 2, true), 676),
        (1, header(3, 3, 1, 0, false), 32),
        // MPEG-2 Layer III, 64 kbit/s at 22.05 kHz: 72 × 64000 / 22050 =
        // 208.98
        (3, header(2, 1, 8, 0, false), 208),
        (3, header(2, 1, 8, 0, true), 209),
        // MPEG-2 Layer II, 160 kbit/s at 24 kHz, and Layer I, 256 kbit/s
        // at 16 kHz: 12 × 256000 / 16000 = 192 slots
        (2, header(2, 2, 14, 1, false), 960),
        (1, header(2, 3, 14, 2, false), 768),
        // MPEG-2.5 Layer III, 8 kbit/s at 8 kHz, and 64 kbit/s at 11.025
        // kHz: 72 × 64000 / 11025 = 417.96
        (3, header(0, 1, 1, 2, false), 72),
        (3, header(0, 1, 8, 0, false), 417),
    ];
    for (layer, header, bytes) in cases {
        let frame = mpeg_frame(&header, bytes);
        let name = format!(
            "layer {layer}, version {}, bit rate {}, rate {}",
            header.version, header.bit_rate_index, header.rate_index
        );
        assert_one_frame(FramedCodec::MpegAudio { layer }, &frame, &name);
    }
}

/// A header of a reserved version, layer, bit rate or rate starts no frame,
/// and neither does one of another layer than the track's. A free format
/// states no bit rate, and its frames are not read
#[test]
fn an_mpeg_audio_header_of_a_reserved_value_or_another_layer_starts_no_frame() {
    let mp3 = FramedCodec::MpegAudio { layer: 3 };
    let header = |version, layer_bits, bit_rate_index, rate_index| MpegHeader {
        version,
        layer_bits,
        bit_rate_index,
        rate_index,
        padding: false,
    };
    for (header, name) in [
        (header(1, 1, 9, 0), "a reserved version"),
        (header(3, 0, 9, 0), "a reserved layer"),
        (header(3, 1, 15, 0), "a bit rate that is not allowed"),
        (header(3, 1, 9, 3), "a reserved rate"),
        (header(3, 2, 9, 0), "Layer II"),
    ] {
        let frame = mpeg_frame(&header, 417);
        assert_eq!(
            frames_in_packet(mp3, &frame),
            FramesInPacket::NoFrame,
            "{name}"
        );
    }

    let free_format = mpeg_frame(&header(3, 1, 0, 0), 417);
    assert_eq!(frames_in_packet(mp3, &free_format), FramesInPacket::NotRead);
    let behind_bytes = [no_frame(40), free_format].concat();
    assert_eq!(
        frames_in_packet(mp3, &behind_bytes),
        FramesInPacket::NotRead
    );
}

/// A TrueHD or MLP access unit is as long as the low 12 bits of its first
/// 16 say, in words of 16 bits. A unit has no sync word. A reading of a
/// packet that does not start with a unit starts at a unit with a major
/// sync: TrueHD's or MLP's by the track's codec
#[test]
fn a_truehd_unit_lasts_its_stated_words_and_a_reading_starts_at_a_major_sync() {
    for words in [2, 11, 58, 0x0FFF] {
        let unit = truehd_unit(words, None);
        assert_one_frame(FramedCodec::TrueHd, &unit, &format!("{words} words"));
    }
    // a unit is no shorter than its header of 4 bytes
    let short = truehd_unit(1, None);
    assert_eq!(
        frames_in_packet(FramedCodec::TrueHd, &short),
        FramesInPacket::NoFrame
    );

    let units = |major_sync| [truehd_unit(58, Some(major_sync)), truehd_unit(12, None)].concat();
    for (codec, major_sync) in [
        (FramedCodec::TrueHd, TRUEHD_MAJOR_SYNC),
        (FramedCodec::Mlp, MLP_MAJOR_SYNC),
    ] {
        let ahead = [no_frame(30), units(major_sync)].concat();
        let read = frames_in_packet(codec, &ahead);
        assert_eq!(read, FramesInPacket::Part(30..30 + 116 + 24), "{codec:?}");
    }
    // the other codec's major sync, and a unit without one
    let of_mlp = [no_frame(30), units(MLP_MAJOR_SYNC)].concat();
    let read = frames_in_packet(FramedCodec::TrueHd, &of_mlp);
    assert_eq!(read, FramesInPacket::NoFrame);
    let without = [no_frame(30), truehd_unit(12, None)].concat();
    let read = frames_in_packet(FramedCodec::TrueHd, &without);
    assert_eq!(read, FramesInPacket::NoFrame);
}

/// A DTS core is `FSIZE` + 1 bytes long. An extension substream states its
/// bytes less one in 16 bits behind a narrow header, and in 20 behind a
/// wide one. An extension substream after a core starts at the next 32-bit
/// boundary, and the bytes up to it are the core's. A packet holds a core
/// and its extension substreams, or extension substreams alone
#[test]
fn a_dts_frame_lasts_its_stated_size_and_a_packet_holds_a_core_and_its_extensions() {
    for fsize in [95, 1005, 16_383] {
        let core = dts_core(fsize);
        assert_one_frame(
            FramedCodec::Dts { cored: false },
            &core,
            &format!("FSIZE {fsize}"),
        );
    }
    for (wide, fsize) in [(false, 2999), (true, 69_999)] {
        let extension = dts_extension_substream(wide, fsize);
        assert_one_frame(
            FramedCodec::Dts { cored: false },
            &extension,
            &format!("{wide} {fsize}"),
        );
    }

    // a core of 1006 bytes, 2 bytes to the boundary, and the extension
    let core = dts_core(1005);
    let extension = dts_extension_substream(false, 2999);
    let packet = [&core[..], &[0, 0], &extension].concat();
    assert_eq!(
        frames_in_packet(FramedCodec::Dts { cored: false }, &packet),
        FramesInPacket::Whole
    );
    let core = dts_core(1007);
    let packet = [core, extension].concat();
    assert_eq!(
        frames_in_packet(FramedCodec::Dts { cored: false }, &packet),
        FramesInPacket::Whole
    );
}

/// Of a DTS track whose frames hold a core, extension substreams alone
/// are no frame, behind bytes that are no frame too. A core with its
/// extension substream is whole frames, and so are two such frames. A core
/// behind bytes that are no frame keeps its extension substream. Of a track
/// whose frames are extension substreams alone, one is a frame
#[test]
fn an_extension_substream_alone_is_no_frame_of_dts_whose_frames_hold_a_core() {
    let cored = FramedCodec::Dts { cored: true };
    let core = dts_core(1007);
    let extension = dts_extension_substream(false, 2999);
    let frame = [&core[..], &extension].concat();
    let cases = [
        (extension.clone(), FramesInPacket::NoFrame),
        (extension.repeat(2), FramesInPacket::NoFrame),
        (
            [no_frame(40), extension.clone()].concat(),
            FramesInPacket::NoFrame,
        ),
        (frame.clone(), FramesInPacket::Whole),
        ([&extension[..], &frame].concat(), FramesInPacket::Whole),
        (frame.repeat(2), FramesInPacket::Whole),
        (
            [no_frame(40), frame.clone()].concat(),
            FramesInPacket::Part(40..40 + frame.len()),
        ),
    ];

    for (n, (packet, expected)) in cases.into_iter().enumerate() {
        assert_eq!(frames_in_packet(cored, &packet), expected, "case {n}");
    }
    let uncored = FramedCodec::Dts { cored: false };
    assert_eq!(frames_in_packet(uncored, &extension), FramesInPacket::Whole);
}

/// A core of 14 bits in each 16, and a little-endian core of 16 or of 14
/// bits, are not read. Such a packet goes on as it is
#[test]
fn a_dts_core_of_14_bits_or_little_endian_is_not_read() {
    for sync in [
        [0x1F, 0xFF, 0xE8, 0x00],
        [0xFE, 0x7F, 0x01, 0x80],
        [0xFF, 0x1F, 0x00, 0xE8],
    ] {
        let frame = padded(&sync, 1006);
        assert_eq!(
            frames_in_packet(FramedCodec::Dts { cored: false }, &frame),
            FramesInPacket::NotRead
        );
        let behind_bytes = [no_frame(40), frame].concat();
        let read = frames_in_packet(FramedCodec::Dts { cored: false }, &behind_bytes);
        assert_eq!(read, FramesInPacket::NotRead);
    }
}

/// Bytes after the last whole frame are no frame: a frame the packet's end
/// cuts, and bytes that hold no frame. Bytes ahead of the first frame are
/// no frame. A packet of a frame's tail holds no whole frame
#[test]
fn bytes_ahead_of_after_and_without_a_whole_frame_are_no_frame() {
    let frame = ac3_frame(0, 20, 768);
    let two = frame.repeat(2);
    let cases = [
        (
            [&two[..], &frame[..300]].concat(),
            FramesInPacket::Part(0..1536),
        ),
        (
            [&two[..], &no_frame(333)].concat(),
            FramesInPacket::Part(0..1536),
        ),
        (
            [no_frame(1000), frame.clone()].concat(),
            FramesInPacket::Part(1000..1768),
        ),
        (
            [&no_frame(100)[..], &two, &no_frame(28)].concat(),
            FramesInPacket::Part(100..1636),
        ),
        (no_frame(1500), FramesInPacket::NoFrame),
        (frame[300..].to_vec(), FramesInPacket::NoFrame),
        (frame[..767].to_vec(), FramesInPacket::NoFrame),
        (Vec::new(), FramesInPacket::NoFrame),
    ];

    for (n, (packet, expected)) in cases.into_iter().enumerate() {
        assert_eq!(
            frames_in_packet(FramedCodec::Ac3, &packet),
            expected,
            "case {n}"
        );
    }

    let mp2 = mpeg_frame(
        &MpegHeader {
            version: 3,
            layer_bits: 2,
            bit_rate_index: 4,
            rate_index: 1,
            padding: false,
        },
        192,
    );
    let glued = [no_frame(303), mp2].concat();
    let read = frames_in_packet(FramedCodec::MpegAudio { layer: 2 }, &glued);
    assert_eq!(read, FramesInPacket::Part(303..495));
    let tag = [&b"TAG"[..], &[0; 125]].concat();
    let tagged = [dts_core(1005), tag].concat();
    let read = frames_in_packet(FramedCodec::Dts { cored: false }, &tagged);
    assert_eq!(read, FramesInPacket::Part(0..1006));
}

/// A sync word in bytes that are no frame starts a reading too. The real
/// frames leave out fewer bytes, and their reading is taken: over a false
/// frame inside the bytes ahead, and over a false header whose frame runs
/// past the packet's end. A packet that starts with a whole frame keeps it,
/// whatever sync word follows. Of two readings that leave out as many
/// bytes, the earlier is taken
#[test]
fn a_sync_word_in_bytes_that_are_no_frame_does_not_win_over_the_real_frames() {
    let frame = ac3_frame(0, 20, 768);
    // a false header of 32 kbit/s at 48 kHz: 128 bytes, inside the 300
    let false_short = [&no_frame(50)[..], &ac3_frame(0, 0, 128), &no_frame(122)].concat();
    let packet = [&false_short[..], &frame].concat();
    let read = frames_in_packet(FramedCodec::Ac3, &packet);
    assert_eq!(read, FramesInPacket::Part(300..1068));

    // a false header of 640 kbit/s: 2560 bytes, past the packet's end
    let false_long = [&no_frame(50)[..], &ac3_frame(0, 37, 128), &no_frame(122)].concat();
    let packet = [&false_long[..], &frame].concat();
    let read = frames_in_packet(FramedCodec::Ac3, &packet);
    assert_eq!(read, FramesInPacket::Part(300..1068));

    let packet = [&frame[..], &false_short].concat();
    let read = frames_in_packet(FramedCodec::Ac3, &packet);
    assert_eq!(read, FramesInPacket::Part(0..768));

    // two readings of one frame of 128 bytes each leave out as many bytes
    let packet = [&false_short[..], &false_short].concat();
    let read = frames_in_packet(FramedCodec::Ac3, &packet);
    assert_eq!(read, FramesInPacket::Part(50..178));
}

/// What ffmpeg's reader of a codec passes over itself, so that no packet
/// of its stream holds those bytes [measured]
#[derive(Debug, Clone, Copy)]
struct PassedOver {
    /// Bytes ahead of the first frame
    ahead: bool,
    /// An ID3v1 tag at the end
    tag: bool,
    /// A frame the file's end cuts, and bytes after the last frame
    end: bool,
}

/// An ID3v1 tag: `TAG` and 125 bytes of fields
fn id3v1_tag() -> Vec<u8> {
    [&b"TAG"[..], &[0; 125]].concat()
}

/// Bytes that hold no frame are left out of each track, and the job warns
/// of how many there were. The blocks are the file's frames and nothing
/// else, each at its count of frames from 0, as mkvmerge writes them.
///
/// Each file is a tone with bytes put in: ahead of the first frame,
/// between two frames and after the last, an ID3v1 tag at the end, or the
/// end cut inside the last frame. ffmpeg's readers pass over some of these
/// bytes themselves, and the job warns of none of those. Its DTS reader
/// passes over the bytes ahead. Its MPEG audio reader passes over the bytes
/// ahead and the tag. Its TrueHD parser passes over each of the shapes but
/// bytes between two units, after which it loses the units up to a later
/// major sync [measured]. No file of TrueHD here has bytes between units.
///
/// The probe reads no first frame of an AC-3 track whose first packet is no
/// frame. The read of the pipe counts its frames at 1536 samples all the
/// same
#[test]
fn bytes_that_hold_no_frame_are_left_out_with_a_warning_and_each_frame_keeps_its_count() {
    let dir = tempfile::tempdir().unwrap();
    let ac3 = encoded_tone(dir.path(), "tone.ac3", 48_000, &["-c:a", "ac3"], "ac3");
    let eac3 = encoded_tone(dir.path(), "tone.eac3", 48_000, &["-c:a", "eac3"], "eac3");
    let dts_frame = Some(FirstFrame {
        source_bits: Some(20),
        ..frames_of(512, 48_000).unwrap()
    });
    let none = PassedOver {
        ahead: false,
        tag: false,
        end: false,
    };
    let mpeg = PassedOver {
        ahead: true,
        tag: true,
        end: false,
    };
    let codecs = [
        (ac3, None, 1536, 48_000, ac3_frame_bytes as FrameBytes, none),
        (
            eac3,
            frames_of(1536, 48_000),
            1536,
            48_000,
            ac3_frame_bytes,
            none,
        ),
        (
            fixture(dir.path(), "tone.dts"),
            dts_frame,
            512,
            48_000,
            dts_core_bytes,
            PassedOver {
                ahead: true,
                ..none
            },
        ),
        (
            fixture(dir.path(), "tone.mp2"),
            None,
            1152,
            44_100,
            mpeg1_frame_bytes,
            mpeg,
        ),
        (
            fixture(dir.path(), "tone.mp3"),
            None,
            1152,
            44_100,
            mpeg1_frame_bytes,
            mpeg,
        ),
        (
            fixture(dir.path(), "tone.thd"),
            None,
            40,
            48_000,
            truehd_unit_bytes,
            PassedOver {
                ahead: true,
                tag: true,
                end: true,
            },
        ),
    ];

    for (path, first_frame, samples, rate, frame_bytes, passed_over) in codecs {
        let stream = std::fs::read(&path).unwrap();
        let frames = frames_of_stream(&stream, frame_bytes);
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(frames.concat(), stream, "{name}: the file is its frames");
        let truehd = name.ends_with(".thd");
        let half = frames.len() / 2;
        let last = frames.last().unwrap().len();
        let between = if truehd { Vec::new() } else { no_frame(333) };
        let put_in = [
            no_frame(1000),
            frames[..half].concat(),
            between.clone(),
            frames[half..].concat(),
            no_frame(500),
        ];
        let left_out_of_put_in = between.len()
            + usize::from(!passed_over.ahead) * 1000
            + usize::from(!passed_over.end) * 500;
        let shapes = [
            ("put in", put_in.concat(), frames.len(), left_out_of_put_in),
            (
                "cut",
                stream[..stream.len() - last / 2].to_vec(),
                frames.len() - 1,
                usize::from(!passed_over.end) * (last - last / 2),
            ),
            (
                "tagged",
                [stream.clone(), id3v1_tag()].concat(),
                frames.len(),
                usize::from(!passed_over.tag) * 128,
            ),
        ];

        for (shape, file, kept, left_out) in shapes {
            let name = format!("{name} {shape}");
            let shaped =
                path.with_file_name(format!("shaped-{}", path.file_name().unwrap().display()));
            std::fs::write(&shaped, file).unwrap();
            let job = sound_alone_job(shaped, first_frame);

            let warnings = run(&job).unwrap();

            match left_out {
                0 => assert_eq!(warnings, Vec::<String>::new(), "{name}"),
                bytes => {
                    let [warning] = &warnings[..] else {
                        panic!("{name}: {warnings:?}");
                    };
                    assert!(
                        warning.contains(&format!(" {bytes} bytes ")),
                        "{name}: {warning}"
                    );
                }
            }
            let (_, scale, packets) = written(&job);
            assert_frames(&packets, &frames[..kept], &name);
            assert_counted(&packets, samples, rate, scale, Duration::ZERO);
        }
    }
}
