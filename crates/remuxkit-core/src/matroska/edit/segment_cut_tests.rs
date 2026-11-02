use super::super::Error;
use super::super::ebml::Header;
use super::super::id;
use super::test_files::{
    attachments, chapter_tags, chapters, clusters, deleted, edited, every_stop_reads_old_or_new,
    every_tear_reads_old_or_new, info, listed_file, segment_of, titled, tracks, void, written,
};
use super::{AttachmentChanges, InPlaceEdits, edit_in_place};
use crate::testing::{Element, cluster, matroska, simple_block};

#[test]
fn an_old_span_that_ends_the_file_is_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    let files: [(&str, &[u8], u64); 2] = [("a.bin", &[1; 20], 61), ("b.bin", &[2; 20], 62)];
    let listed = [id::INFO, id::TRACKS, id::ATTACHMENTS];
    let elements = vec![
        info("A"),
        tracks(),
        void(120),
        clusters(),
        attachments(&files),
    ];
    let source = matroska(segment_of(&listed, 20, elements));
    let path = written(dir.path(), &source);
    let edits = InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: vec![deleted(2, 62)],
            added: Vec::new(),
        }),
        ..InPlaceEdits::default()
    };

    let identity = edited(&path, &edits);
    assert_eq!(identity.attachments.len(), 1);
    let cut = source.len() as u64 - std::fs::metadata(&path).unwrap().len();
    let old_attachments = attachments(&files).bytes().len() as u64;
    assert_eq!(cut, old_attachments, "the old Attachments goes");
    every_stop_reads_old_or_new(&source, &edits);
    every_tear_reads_old_or_new(&source, &edits, 512);
}

#[test]
fn a_cut_never_takes_a_cluster_an_old_span_of_a_wrong_size_hides() {
    let dir = tempfile::tempdir().unwrap();
    let listed = [id::INFO, id::TRACKS, id::CHAPTERS, id::TAGS];
    let last = cluster(10, vec![simple_block(1, 0, b"last")]);
    let elements = vec![
        info("A"),
        tracks(),
        chapters(),
        clusters(),
        chapter_tags(),
        last.clone(),
    ];
    let mut source = matroska(segment_of(&listed, 20, elements));
    // the Tags' size runs over the last cluster to the end of the file
    let last_len = last.bytes().len();
    let tags_at = source.len() - last_len - chapter_tags().bytes().len();
    let tags = Header::parse(&source[tags_at..]).unwrap();
    let size = tags.size.unwrap() as usize + last_len;
    let one_byte_size = tags.size_length == 1 && size < 127;
    assert!(one_byte_size, "a one-byte size holds {size}");
    source[tags_at + 4] = 0x80 | size as u8;
    let path = written(dir.path(), &source);
    let edits = InPlaceEdits {
        drop_chapters: true,
        ..InPlaceEdits::default()
    };

    edit_in_place(&path, &edits, &mut |_| {}).unwrap();
    let after = std::fs::read(&path).unwrap();
    assert_eq!(after.len(), source.len(), "nothing is cut");
    let cluster_at = source.len() - last_len;
    assert!(
        after[cluster_at..] == source[cluster_at..],
        "the cluster stays"
    );
}

/// A file whose Segment holds nothing that has room for a longer title,
/// with `after` past its end
fn followed_by(after: &[u8]) -> (Vec<u8>, usize) {
    let mut bytes = listed_file(vec![info("A"), tracks(), clusters()]);
    let segment_end = bytes.len();
    bytes.extend(after);
    (bytes, segment_end)
}

const LONG_TITLE: &str = "a title longer than the Void after the SeekHead holds";

/// Edits a file of `followed_by(after)` to a long title. Asserts that the
/// edit is refused and changes nothing, or keeps every byte past the
/// Segment
fn keeps_what_follows_the_segment(after: &[u8]) {
    let dir = tempfile::tempdir().unwrap();
    let (source, segment_end) = followed_by(after);
    let path = written(dir.path(), &source);

    let edited = edit_in_place(&path, &titled(LONG_TITLE), &mut |_| {});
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

#[test]
fn random_bytes_past_the_segment_are_kept() {
    let mut state = 0x2545_F491_4F6C_DD1D_u64;
    let random: Vec<u8> = (0..100 << 10)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect();

    keeps_what_follows_the_segment(&random);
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

    let identity = edited(&path, &titled(LONG_TITLE));
    assert_eq!(identity.title.as_deref(), Some(LONG_TITLE));
    let len = std::fs::metadata(&path).unwrap().len() as usize;
    let cut = len > segment_end && len < source.len();
    assert!(cut, "{len} against {} with the leftovers", source.len());
}
