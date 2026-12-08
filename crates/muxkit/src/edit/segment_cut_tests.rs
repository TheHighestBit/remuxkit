use super::super::ebml::Header;
use super::super::id;
use super::test_files::{
    attachments, chapter_tags, chapters, clusters, deleted, edited, every_stop_reads_old_or_new,
    every_tear_reads_old_or_new, info, segment_of, tracks, void, written,
};
use super::{AttachmentChanges, ChapterEdit, InPlaceEdits, edit_in_place};
use crate::test_media_type;
use crate::testing::{cluster, matroska, simple_block};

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
        chapters: ChapterEdit::Drop,
        ..InPlaceEdits::default()
    };

    edit_in_place(&path, &edits, test_media_type, &mut |_| {}).unwrap();
    let after = std::fs::read(&path).unwrap();
    assert_eq!(after.len(), source.len(), "nothing is cut");
    let cluster_at = source.len() - last_len;
    assert!(
        after[cluster_at..] == source[cluster_at..],
        "the cluster stays"
    );
}
