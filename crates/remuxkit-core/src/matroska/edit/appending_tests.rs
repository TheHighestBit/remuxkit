use super::super::Error;
use super::edit_in_place;
use super::test_files::{
    TITLE_NO_FRONT_ROOM_HOLDS, clusters, edited, info, listed_file, titled, tracks, void, written,
};
use crate::matroska::test_media_type;
use crate::testing::{Element, matroska};

/// A file whose Segment holds nothing that has room for a longer title,
/// with `after` past its end
fn followed_by(after: &[u8]) -> (Vec<u8>, usize) {
    let mut bytes = listed_file(vec![info("A"), tracks(), clusters()]);
    let segment_end = bytes.len();
    bytes.extend(after);
    (bytes, segment_end)
}

/// Edits a file of `followed_by(after)` to a long title. Asserts that the
/// edit is refused and changes nothing, or keeps every byte past the
/// Segment
fn keeps_what_follows_the_segment(after: &[u8]) {
    let dir = tempfile::tempdir().unwrap();
    let (source, segment_end) = followed_by(after);
    let path = written(dir.path(), &source);

    let edited = edit_in_place(
        &path,
        &titled(TITLE_NO_FRONT_ROOM_HOLDS),
        test_media_type,
        &mut |_| {},
    );
    let bytes = std::fs::read(&path).unwrap();
    match edited {
        Err(Error::Format(reason)) => {
            assert!(reason.contains("bytes follow the Segment"), "{reason}");
            assert!(bytes == source, "a refused edit writes nothing");
        }
        Err(error) => panic!("{error}"),
        Ok(()) => {
            let kept = bytes.ends_with(after) && bytes.len() >= source.len();
            assert!(kept, "{} bytes past {segment_end}", bytes.len());
        }
    }
}

#[test]
fn zeros_past_the_segment_are_kept() {
    keeps_what_follows_the_segment(&[0; 64]);
}

/// `len` bytes of a fixed pseudo-random sequence
fn random_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn random_bytes_past_the_segment_are_kept() {
    keeps_what_follows_the_segment(&random_bytes(100 << 10));
}

#[test]
fn a_void_then_another_matroska_file_past_the_segment_are_kept() {
    let mut after = void(100).bytes();
    after.extend(matroska(vec![info("B"), tracks(), clusters()]));

    keeps_what_follows_the_segment(&after);
}

#[test]
fn a_second_segment_after_the_first_is_not_written_over() {
    keeps_what_follows_the_segment(&matroska(vec![info("B")]));
}

#[test]
fn the_leftovers_of_a_stopped_edit_are_written_over_and_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    // what a stop before the Segment's size leaves past it
    let leftovers: Vec<u8> = [info("A stopped title"), tracks(), void(80)]
        .iter()
        .flat_map(Element::bytes)
        .collect();
    let (source, segment_end) = followed_by(&leftovers);
    let path = written(dir.path(), &source);

    // the whole check that `edited` runs finds the file ending where its
    // Segment does
    let identity = edited(&path, &titled(TITLE_NO_FRONT_ROOM_HOLDS));
    assert_eq!(identity.title.as_deref(), Some(TITLE_NO_FRONT_ROOM_HOLDS));
    let len = std::fs::metadata(&path).unwrap().len() as usize;
    assert!(len > segment_end, "Info goes past the old end, at {len}");
}

/// What a stop inside an appending write leaves past the Segment: whole
/// Info and a Tracks whose header claims more bytes than follow it
fn torn_leftovers() -> Vec<u8> {
    let mut leftovers = info("A stopped title").bytes();
    let tracks = tracks().bytes();
    leftovers.extend(&tracks[..tracks.len() - 10]);
    leftovers
}

#[test]
fn an_appended_element_a_stop_cut_short_is_written_over_and_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let (source, segment_end) = followed_by(&torn_leftovers());
    let path = written(dir.path(), &source);

    // the whole check that `edited` runs finds the file ending where its
    // Segment does
    let identity = edited(&path, &titled(TITLE_NO_FRONT_ROOM_HOLDS));
    assert_eq!(identity.title.as_deref(), Some(TITLE_NO_FRONT_ROOM_HOLDS));
    let len = std::fs::metadata(&path).unwrap().len() as usize;
    assert!(len > segment_end, "Info goes past the old end, at {len}");
}

#[test]
fn a_header_a_stop_cut_short_past_the_segment_is_kept() {
    // the first three bytes of an Attachments ID
    keeps_what_follows_the_segment(&[0x19, 0x41, 0xA4]);
}

#[test]
fn an_element_cut_short_after_bytes_that_are_not_an_edits_is_kept() {
    let mut after = vec![0; 16];
    after.extend(torn_leftovers());

    keeps_what_follows_the_segment(&after);
}

#[test]
fn a_void_that_claims_more_bytes_than_follow_is_kept() {
    // a Void ID and a two-byte size of 16,000
    let mut after = vec![0xEC, 0x7E, 0x80];
    after.extend(random_bytes(5_000));

    keeps_what_follows_the_segment(&after);
}

#[test]
fn an_element_that_claims_more_bytes_than_the_segment_holds_is_kept() {
    // an Attachments ID and an eight-byte size of 2^40
    let mut after = vec![0x19, 0x41, 0xA4, 0x69, 0x01, 0, 0x01, 0, 0, 0, 0, 0];
    after.extend(random_bytes(5_000));

    keeps_what_follows_the_segment(&after);
}
