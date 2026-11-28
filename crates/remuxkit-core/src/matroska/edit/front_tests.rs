use std::path::Path;

use super::super::id::{self, Id};
use super::test_files::{
    attachments, chapter_tags, chapters, clusters, edited, every_stop_reads_old_or_new,
    every_tear_reads_old_or_new, file_after, flags, info, language, layout_of, named, segment_of,
    short_listed_file, short_seek_head, titled, top_level, track_edit, tracks, tracks_with_private,
    void, writes_of, written,
};
use super::{AddedAttachment, AttachmentChanges, InPlaceEdits, plan};
use crate::matroska::test_media_type;
use crate::matroska::{Edit, EntryEdits, TrackFlag};
use crate::testing::{Element, matroska};

/// The IDs of the Segment's children ahead of its first Cluster, as a
/// reader that walks the file from its start finds them
fn front(path: &Path) -> Vec<Id> {
    let all = top_level(path);
    let clusters = all.iter().position(|id| *id == id::CLUSTER);
    all[..clusters.unwrap_or(all.len())].to_vec()
}

fn holds_info_and_tracks(front: &[Id]) -> bool {
    front.contains(&id::INFO) && front.contains(&id::TRACKS)
}

/// Whether the first SeekHead of the file at `path` lists another
fn first_seek_head_points(path: &Path) -> bool {
    let layout = layout_of(path);
    let entries = &layout.seek_heads[0].entries;
    entries.iter().any(|(id, _)| *id == id::SEEK_HEAD)
}

fn grown(path: &Path, source: &[u8]) -> u64 {
    std::fs::metadata(path).unwrap().len() - source.len() as u64
}

/// A file with no Void ahead of its clusters. Its SeekHead lists Info,
/// Tracks, Chapters and Tags, which follow it in that order
fn packed_file() -> Vec<u8> {
    packed_file_with(0, 0)
}

/// `packed_file` with a Void of `pad` bytes ahead of Info, and a
/// CodecPrivate of `private` bytes in track 2
fn packed_file_with(pad: usize, private: usize) -> Vec<u8> {
    let listed = [id::INFO, id::TRACKS, id::CHAPTERS, id::TAGS];
    let mut elements = Vec::new();
    if pad >= 2 {
        let wide = Element::Data(id::VOID, vec![0; pad]);
        elements.push(Element::Wide(id::VOID, vec![wide]));
    }

    elements.extend([
        info("A"),
        tracks_with_private(private),
        chapters(),
        chapter_tags(),
        clusters(),
    ]);
    matroska(segment_of(&listed, 0, elements))
}

/// The states of the edit of `source` by `edits`, each with a label. Each
/// stop after a write is one, and so is each write torn at a boundary of
/// `block` bytes
fn states(source: &[u8], edits: &InPlaceEdits, block: u64) -> Vec<(Vec<u8>, String)> {
    let dir = tempfile::tempdir().unwrap();
    let path = written(dir.path(), source);
    let plan = plan(&path, edits, test_media_type).unwrap();
    let writes = writes_of(&plan);
    let mut states = Vec::new();
    for (done, write) in writes.iter().enumerate() {
        let stop = file_after(source, &plan, done, 0);
        states.push((stop, format!("after {done} writes")));
        let end = write.at + write.length();
        for boundary in ((write.at / block + 1) * block..end).step_by(block as usize) {
            let torn = (boundary - write.at) as usize;
            let label = format!("write {done} at {} torn at {boundary}", write.at);
            states.push((file_after(source, &plan, done, torn), label));
        }
    }

    let done = file_after(source, &plan, writes.len(), 0);
    states.push((done, "after every write".to_owned()));
    states
}

/// The labels of the states of the edit of `source` by `edits` that a
/// reader walking from the file's start finds no Info or no Tracks in.
/// Asserts that they follow one another, and that the edit leaves both
/// in front
fn states_without_front_elements(source: &[u8], edits: &InPlaceEdits, block: u64) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let mut without = Vec::new();
    let mut places = Vec::new();
    for (place, (state, label)) in states(source, edits, block).into_iter().enumerate() {
        if !holds_info_and_tracks(&front(&written(dir.path(), &state))) {
            without.push(label);
            places.push(place);
        }
    }

    let one_stretch = places.windows(2).all(|pair| pair[1] == pair[0] + 1);
    assert!(one_stretch, "{without:?}");
    assert!(
        !without.contains(&"after every write".to_owned()),
        "{without:?}"
    );
    without
}

#[test]
fn a_title_edit_without_padding_keeps_info_ahead_of_the_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let source = packed_file();
    let path = written(dir.path(), &source);
    let title = "A title longer than the first";

    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    let front = front(&path);
    assert!(holds_info_and_tracks(&front), "{front:?}");
    assert!(!first_seek_head_points(&path), "no pointer left");
    let chapters = chapters().bytes().len() as u64;
    assert_eq!(grown(&path, &source), chapters, "the Chapters make way");
}

#[test]
fn a_title_edit_without_padding_reads_old_or_new_at_every_stop() {
    let source = packed_file();
    let edits = titled("A title longer than the first");

    every_stop_reads_old_or_new(&source, &edits);
    for block in [512, 4096] {
        every_tear_reads_old_or_new(&source, &edits, block);
    }

    // after the Void over the old Info and Tracks, and after their copies
    // go into it
    let without = states_without_front_elements(&source, &edits, 512);
    assert_eq!(without, ["after 6 writes", "after 7 writes"]);
}

/// The name the edit of `tracks_edit` gives track 2
fn round_name(round: usize) -> String {
    format!("Name {}", "n".repeat(round * 7 % 30))
}

/// One of ten edits of Tracks in a row, each of track 2's name, language
/// and flags
fn tracks_edit(round: usize) -> InPlaceEdits {
    let (iso_639_2, bcp47) = [("fre", "fr"), ("ger", "de"), ("jpn", "ja")][round % 3];
    let entry = EntryEdits {
        name: Edit::Set(round_name(round)),
        language: Some(language(iso_639_2, bcp47)),
        ..flags(&[
            (TrackFlag::Forced, round.is_multiple_of(2)),
            (TrackFlag::Default, round.is_multiple_of(3)),
        ])
    };
    InPlaceEdits {
        tracks: vec![track_edit(2, entry)],
        ..InPlaceEdits::default()
    }
}

#[test]
fn chained_tracks_edits_keep_tracks_ahead_of_the_clusters() {
    let dir = tempfile::tempdir().unwrap();
    let listed = [id::INFO, id::TRACKS, id::TAGS];
    let elements = vec![info("A"), tracks(), void(30), chapter_tags(), clusters()];
    let source = matroska(segment_of(&listed, 20, elements));
    let path = written(dir.path(), &source);

    for round in 0..10 {
        let before = std::fs::read(&path).unwrap();
        let edits = tracks_edit(round);
        let identity = edited(&path, &edits);
        assert_eq!(identity.tracks[1].name, Some(round_name(round)));
        let front = front(&path);
        assert!(front.contains(&id::TRACKS), "round {round}: {front:?}");
        assert!(!first_seek_head_points(&path), "round {round}: no pointer");
        every_stop_reads_old_or_new(&before, &edits);
        every_tear_reads_old_or_new(&before, &edits, 512);
        states_without_front_elements(&before, &edits, 512);
    }

    assert_eq!(grown(&path, &source), 0, "nothing grows");
}

/// A file whose SeekHead lists Info and Tracks, its positions a byte each,
/// then `elements` that start with Info. Tracks lies `tracks_after` bytes
/// after Info ends
fn short_seek_head_file(elements: Vec<Element>, tracks_after: u64) -> Vec<u8> {
    let at = short_seek_head(&[(id::INFO, 0), (id::TRACKS, 0)])
        .bytes()
        .len() as u64;
    let tracks_at = at + info("A").bytes().len() as u64 + tracks_after;
    let mut segment = vec![short_seek_head(&[(id::INFO, at), (id::TRACKS, tracks_at)])];
    segment.extend(elements);
    matroska(segment)
}

#[test]
fn a_seek_head_that_outgrows_its_place_before_info_stays_whole() {
    let dir = tempfile::tempdir().unwrap();
    let elements = vec![info("A"), tracks(), void(100), clusters()];
    let source = short_seek_head_file(elements, 0);
    let path = written(dir.path(), &source);
    let title = "A title that takes more bytes than before";

    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    let front = front(&path);
    assert!(front.contains(&id::INFO), "{front:?}");
    assert!(!first_seek_head_points(&path), "no pointer left");
    assert_eq!(grown(&path, &source), 0, "the file keeps its length");
    every_stop_reads_old_or_new(&source, &titled(title));
    every_tear_reads_old_or_new(&source, &titled(title), 512);
    let without = states_without_front_elements(&source, &titled(title), 512);
    assert_eq!(without, Vec::<String>::new());
}

#[test]
fn a_gathered_seek_head_drops_its_entry_of_the_one_past_the_clusters() {
    let dir = tempfile::tempdir().unwrap();
    // Info and Tracks both make the trip, so the SeekHead past the clusters
    // lists nothing else
    let elements = vec![info("A"), void(30), tracks(), void(40), clusters()];
    let source = short_seek_head_file(elements, 30);
    let path = written(dir.path(), &source);
    let title = "A title that takes more bytes than before";

    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    let layout = layout_of(&path);
    let entries: Vec<Id> = (layout.seek_heads[0].entries.iter())
        .map(|(id, _)| *id)
        .collect();
    let lists_both = entries.len() == 2 && !entries.contains(&id::SEEK_HEAD);
    assert!(lists_both, "{entries:x?}");
    let front = front(&path);
    assert!(holds_info_and_tracks(&front), "{front:?}");
    assert_eq!(grown(&path, &source), 0);
    every_stop_reads_old_or_new(&source, &titled(title));
}

#[test]
fn a_rename_keeps_tracks_in_front_when_it_moves() {
    let dir = tempfile::tempdir().unwrap();
    let source = packed_file();
    let path = written(dir.path(), &source);
    let name = "A name that does not fit where the old one was";

    let identity = edited(&path, &named(2, name));
    assert_eq!(identity.tracks[1].name.as_deref(), Some(name));
    let front = front(&path);
    assert!(front.contains(&id::TRACKS), "{front:?}");
}

#[test]
fn both_passes_read_old_or_new_when_torn_at_any_block_boundary() {
    let edits = [
        titled("A title longer than the first"),
        named(2, "A name that does not fit where the old one was"),
    ];
    let mut second_passes = 0;
    for pad in (0..1100).step_by(131) {
        for private in [0, 900] {
            let source = packed_file_with(pad, private);
            for edits in &edits {
                every_stop_reads_old_or_new(&source, edits);
                for block in [512, 4096] {
                    every_tear_reads_old_or_new(&source, edits, block);
                }

                // a second pass leaves states without Info or Tracks in front
                let without = states_without_front_elements(&source, edits, 512);
                second_passes += usize::from(!without.is_empty());
            }
        }
    }

    assert!(
        second_passes >= 4,
        "{second_passes} edits took a second pass"
    );
}

/// An edit that adds a small attachment, and touches neither Info nor
/// Tracks
fn attached(dir: &Path) -> InPlaceEdits {
    let added = dir.join("small.bin");
    std::fs::write(&added, [5; 30]).unwrap();
    InPlaceEdits {
        attachments: Some(AttachmentChanges {
            deleted: Vec::new(),
            added: vec![AddedAttachment {
                path: added,
                name: "small.bin".to_owned(),
            }],
        }),
        ..InPlaceEdits::default()
    }
}

#[test]
fn the_next_edit_brings_home_what_a_stop_between_the_passes_left_away() {
    let dir = tempfile::tempdir().unwrap();
    let source = packed_file();
    let edits = titled("A title longer than the first");
    let stopped = (states(&source, &edits, 512).into_iter())
        .map(|(state, _)| state)
        .find(|state| !holds_info_and_tracks(&front(&written(dir.path(), state))))
        .expect("a stop between the passes");
    let path = written(dir.path(), &stopped);

    let identity = edited(&path, &attached(dir.path()));
    assert_eq!(
        identity.title.as_deref(),
        Some("A title longer than the first")
    );
    let front = front(&path);
    assert!(holds_info_and_tracks(&front), "{front:?}");
}

#[test]
fn the_next_edit_gathers_what_a_stop_after_a_pointer_left() {
    let dir = tempfile::tempdir().unwrap();
    let elements = vec![info("A"), tracks(), void(100), clusters()];
    let source = short_seek_head_file(elements, 0);
    let edits = titled("A title that takes more bytes than before");
    let stopped = (states(&source, &edits, 512).into_iter().rev())
        .map(|(state, _)| state)
        .find(|state| first_seek_head_points(&written(dir.path(), state)))
        .expect("a stop with the first SeekHead pointing to another");
    let path = written(dir.path(), &stopped);
    // a flag written over its own value, so the SeekHead lists nothing new
    let flag = InPlaceEdits {
        tracks: vec![track_edit(1, flags(&[(TrackFlag::Default, false)]))],
        ..InPlaceEdits::default()
    };

    edited(&path, &flag);
    assert!(
        !first_seek_head_points(&path),
        "{:x?}",
        layout_of(&path).seek_heads
    );
}

#[test]
fn info_takes_the_merged_void_up_to_its_last_byte() {
    let dir = tempfile::tempdir().unwrap();
    let fonts = [("a.ttf", &[3; 20_000][..], 61)];
    let listed = [id::INFO, id::TRACKS, id::ATTACHMENTS];
    let elements = vec![info("A"), tracks(), attachments(&fonts), clusters()];
    let source = matroska(segment_of(&listed, 40, elements));
    let path = written(dir.path(), &source);
    // the Void after the SeekHead and the old Info hold the new Info alone
    // from where the Void starts, its header written over the Void's
    let merged = 40 + info("A").bytes().len();
    let title = "T".repeat(merged - info("").bytes().len() - 1);

    let identity = edited(&path, &titled(&title));
    assert_eq!(identity.title.as_deref(), Some(&title[..]));
    let front = front(&path);
    let all_in_front = holds_info_and_tracks(&front) && front.contains(&id::ATTACHMENTS);
    assert!(all_in_front, "{front:?}");
    assert_eq!(grown(&path, &source), 0);
    every_stop_reads_old_or_new(&source, &titled(&title));
}

#[test]
fn an_attachment_over_a_mebibyte_never_moves_out_of_the_way() {
    let dir = tempfile::tempdir().unwrap();
    let big = vec![4; (1 << 20) + 1];
    let fonts = [("big.ttf", &big[..], 61)];
    let listed = [id::INFO, id::TRACKS, id::ATTACHMENTS];
    let elements = vec![info("A"), tracks(), attachments(&fonts), clusters()];
    let source = matroska(segment_of(&listed, 0, elements));
    let path = written(dir.path(), &source);
    let title = "A title longer than what the front holds";

    let identity = edited(&path, &titled(title));
    assert_eq!(identity.title.as_deref(), Some(title));
    let front = front(&path);
    assert!(front.contains(&id::ATTACHMENTS), "{front:?}");
    assert!(!front.contains(&id::INFO), "Info goes past the clusters");
    assert!(grown(&path, &source) < 1 << 10, "{}", grown(&path, &source));
}

/// A Lavf-like file of a SeekHead of five entries, a Void of 40 bytes,
/// Info, Tracks and Attachments of 20 KB ahead of the clusters
fn five_entries_file() -> Vec<u8> {
    let fonts = [("a.ttf", &[3; 20_000][..], 61)];
    let listed = [id::INFO, id::TRACKS, id::ATTACHMENTS, id::TAGS, id::CUES];
    let cues = Element::Master(id::CUES, vec![]);
    let elements = vec![
        info("A"),
        tracks(),
        attachments(&fonts),
        clusters(),
        chapter_tags(),
        cues,
    ];
    short_listed_file(&listed, 40, elements)
}

/// Asserts that a title of `title_length` keeps every element ahead of the
/// clusters of `five_entries_file`, and the file at its length
fn keeps_five_entries_file_in_front(title_length: usize) {
    let dir = tempfile::tempdir().unwrap();
    let source = five_entries_file();
    let path = written(dir.path(), &source);
    let title = "T".repeat(title_length);

    let identity = edited(&path, &titled(&title));
    assert_eq!(identity.title.as_deref(), Some(&title[..]));
    let front = front(&path);
    let all_in_front = holds_info_and_tracks(&front) && front.contains(&id::ATTACHMENTS);
    assert!(all_in_front, "{front:?}");
    assert_eq!(grown(&path, &source), 0);
    every_stop_reads_old_or_new(&source, &titled(&title));
    every_tear_reads_old_or_new(&source, &titled(&title), 512);
}

#[test]
fn a_seek_head_of_five_entries_leaves_info_the_room_it_needs() {
    // the Void and the old Info hold the new Info but for two bytes, which
    // a far position in eight bytes takes from them
    let merged = 40 + info("A").bytes().len();
    keeps_five_entries_file_in_front(merged - info("").bytes().len() - 2);
}

#[test]
fn info_takes_the_bytes_the_seek_head_gives_back() {
    // the new Info fills the Void and the old Info. The SeekHead grows for
    // the far copy, and shrinks back when it lists the new Info
    let merged = 40 + info("A").bytes().len();
    keeps_five_entries_file_in_front(merged - info("").bytes().len());
}
