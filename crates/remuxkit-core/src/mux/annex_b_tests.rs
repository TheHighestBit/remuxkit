//! The NAL units of a byte stream in the form of Annex B of ITU-T H.265:
//! each unit behind a start code of 0x000001, with a zero byte in front of
//! the code or several, which belong to no unit. Held against bytes written
//! by hand

use std::io::{self, Read};

use super::annex_b::{AnnexBUnits, READ_BYTES, UnitEnd, UnitRead};

/// A reader that gives at most `piece` bytes a read, so that a read ends
/// at every place the tests choose
struct InPieces<'a> {
    bytes: &'a [u8],
    piece: usize,
}

impl Read for InPieces<'_> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let count = self.piece.min(into.len()).min(self.bytes.len());
        into[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];

        Ok(count)
    }
}

/// Each unit of `bytes` read in reads of `piece` bytes, with where it
/// starts and how it ends, and the bytes ahead of the first start code
fn units_in_pieces(bytes: &[u8], piece: usize) -> (Vec<(Vec<u8>, UnitRead)>, u64) {
    let mut units = AnnexBUnits::new(InPieces { bytes, piece });
    let mut read = Vec::new();
    loop {
        let mut unit = Vec::new();
        match units.next_unit(&mut unit, usize::MAX).unwrap() {
            Some(at) => read.push((unit, at)),
            None => return (read, units.bytes_ahead()),
        }
    }
}

/// The units of `bytes`, read whole
fn units(bytes: &[u8]) -> Vec<Vec<u8>> {
    let (units, _) = units_in_pieces(bytes, usize::MAX);

    units.into_iter().map(|(unit, _)| unit).collect()
}

#[test]
fn a_unit_lies_between_two_start_codes_of_three_or_of_four_bytes() {
    let stream = [
        &[0, 0, 1, 0x40, 0x01, 0x0C][..],
        &[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x60],
        &[0, 0, 1, 0x26, 0x01, 0xAF],
    ]
    .concat();

    let (read, ahead) = units_in_pieces(&stream, usize::MAX);

    let units: Vec<&[u8]> = read.iter().map(|(unit, _)| &unit[..]).collect();
    assert_eq!(
        units,
        [
            &[0x40, 0x01, 0x0C][..],
            &[0x42, 0x01, 0x01, 0x60],
            &[0x26, 0x01, 0xAF]
        ]
    );
    let starts: Vec<u64> = read.iter().map(|(_, read)| read.at).collect();
    assert_eq!(starts, [3, 10, 17]);
    let ends: Vec<UnitEnd> = read.iter().map(|(_, read)| read.end).collect();
    assert_eq!(
        ends,
        [
            UnitEnd::AtAStartCode,
            UnitEnd::AtAStartCode,
            UnitEnd::AtTheStreamsEnd
        ]
    );
    assert_eq!(ahead, 0);
}

/// trailing_zero_8bits and the zero_byte of a start code belong to no unit.
/// A unit that ends with an emulation prevention byte keeps it
#[test]
fn zero_bytes_ahead_of_a_start_code_and_at_the_streams_end_belong_to_no_unit() {
    let stream = [
        &[0, 0, 1, 0x26, 0x01, 0x80, 0, 0, 0, 0, 0][..],
        &[0, 0, 0, 1, 0x02, 0x01, 0x80, 0, 0, 3],
        &[0, 0, 1, 0x02, 0x01, 0x80, 0, 0],
    ]
    .concat();

    assert_eq!(
        units(&stream),
        [
            vec![0x26, 0x01, 0x80],
            vec![0x02, 0x01, 0x80, 0, 0, 3],
            vec![0x02, 0x01, 0x80],
        ]
    );
}

/// The emulation prevention bytes of a unit stay as they are
#[test]
fn a_units_emulation_prevention_bytes_stay() {
    let unit = [
        0x42, 0x01, 0x01, 0x22, 0x20, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0x99,
    ];
    let stream = [&[0, 0, 0, 1][..], &unit].concat();

    assert_eq!(units(&stream), [unit.to_vec()]);
}

/// A unit of one byte is a unit. Two start codes in a row have no unit
/// between them, and none is given
#[test]
fn a_unit_of_one_byte_is_given_and_one_of_none_is_passed_over() {
    let stream = [
        &[0, 0, 1, 0x26][..],
        &[0, 0, 1],
        &[0, 0, 0, 1],
        &[0, 0, 1, 0x40, 0x01],
    ]
    .concat();

    assert_eq!(units(&stream), [vec![0x26], vec![0x40, 0x01]]);
}

/// A read that ends inside a start code, or inside a unit, gives the units
/// a whole read gives
#[test]
fn a_read_that_ends_inside_a_start_code_or_a_unit_gives_the_same_units() {
    let stream = [
        &[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, 0xFF][..],
        &[0, 0, 1, 0x42, 0x01, 0, 0, 3, 1, 0x60],
        &[0, 0, 0, 0, 1, 0x44, 0x01, 0xC1],
        &[0, 0, 1, 0x26, 0x01, 0xAF, 0, 0x01, 0, 0],
    ]
    .concat();
    let whole = units_in_pieces(&stream, usize::MAX);
    assert_eq!(whole.0.len(), 4);

    for piece in 1..stream.len() {
        assert_eq!(units_in_pieces(&stream, piece), whole, "reads of {piece}");
    }
}

/// A unit longer than the bytes read at a time comes whole
#[test]
fn a_unit_longer_than_a_read_comes_whole() {
    let long: Vec<u8> = (0..3 << 20).map(|n| (n % 251 + 1) as u8).collect();
    let stream = [&[0, 0, 1][..], &long, &[0, 0, 1, 0x26, 0x01]].concat();

    assert_eq!(units(&stream), [long, vec![0x26, 0x01]]);
}

/// The read of a unit stops inside it once the bytes it is appended to
/// hold more than the most they may. It takes one read of the stream past
/// them at the most
#[test]
fn the_read_of_a_unit_stops_one_read_past_the_most_it_may_append() {
    let long: Vec<u8> = (0..5 << 20).map(|n| (n % 251 + 1) as u8).collect();
    let stream = [&[0, 0, 1][..], &long, &[0, 0, 1, 0x26, 0x01]].concat();
    let most = 2 << 20;
    let mut taken = io::Cursor::new(&stream[..]);
    let mut units = AnnexBUnits::new(&mut taken);
    let mut unit = vec![0xEE; 7];

    let read = units.next_unit(&mut unit, most).unwrap().unwrap();

    assert_eq!(read.end, UnitEnd::PastTheMost);
    assert!(unit.len() > most);
    assert_eq!(unit[..7], [0xEE; 7], "the bytes held stay");
    assert_eq!(unit[7..], long[..unit.len() - 7]);
    drop(units);
    assert!(taken.position() as usize <= most + READ_BYTES);
}

/// Bytes ahead of the first start code belong to no unit. The zero bytes in
/// front of the start code are leading_zero_8bits, and do not count
#[test]
fn bytes_ahead_of_the_first_start_code_are_counted_and_left_out() {
    let stream = [&[0x12, 0x34, 0, 0x56][..], &[0, 0, 0, 0, 1, 0x26, 0x01]].concat();
    let (read, ahead) = units_in_pieces(&stream, usize::MAX);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].0, [0x26, 0x01]);
    assert_eq!(ahead, 4);
    // in reads of two bytes, and of one, the zeros run across reads
    assert_eq!(units_in_pieces(&stream, 2).1, 4);
    let junk = [&[0x12, 0, 0, 0x34][..], &[0, 0, 1, 0x26, 0x01]].concat();
    assert_eq!(units_in_pieces(&junk, 1).1, 4);

    let (_, leading) = units_in_pieces(&[0, 0, 0, 0, 0, 1, 0x26, 0x01], usize::MAX);
    assert_eq!(leading, 0);

    // a stream without a start code is all bytes ahead of one
    let (read, ahead) = units_in_pieces(&[0x12, 0, 0x34, 0, 0], usize::MAX);
    assert!(read.is_empty());
    assert_eq!(ahead, 3);
}

/// The stream's last unit ends at the stream's end, which says nothing of
/// whether the unit is whole
#[test]
fn the_last_unit_ends_at_the_streams_end() {
    let stream = [
        &[0, 0, 1, 0x40, 0x01][..],
        &[0, 0, 1, 0x26, 0x01, 0xAF, 0x13],
    ]
    .concat();
    let cut = &stream[..stream.len() - 2];

    let (read, _) = units_in_pieces(cut, usize::MAX);

    assert_eq!(read[1].0, [0x26, 0x01]);
    assert_eq!(read[1].1.end, UnitEnd::AtTheStreamsEnd);
}
