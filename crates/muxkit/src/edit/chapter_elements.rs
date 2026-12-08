use std::io::{BufReader, Read, Seek};

use super::super::Error;
use super::super::chapters::{self, ChapterRow, ChapterUids};
use super::super::check::crc_holds_in;
use super::super::ebml::Header;
use super::super::id;
use super::super::layout::{Layout, Placed};
use super::elements::{MOST_MASTER_BYTES, NewElement, Replacement, editable, read_whole};
use super::refused;
use super::writes::Piece;

/// What a list of chapters makes of a file's Chapters
pub(super) struct ListedChapters {
    /// `None` where the file's one Chapters holds the list already
    pub(super) replacement: Option<Replacement>,
    /// The editions and the chapters the file then holds
    pub(super) uids: ChapterUids,
    /// Whether the list writes a ChapLanguageBCP47 that the file's
    /// chapters do not hold
    pub(super) adds_bcp47: bool,
}

/// One Chapters of `rows` in place of every Chapters the edit may write.
/// `rows` hold one row at least.
///
/// The rows are written over the file's Chapters as `Chapters::of_rows`
/// writes them. Where the file has several, those are the ones
/// `Layout::listed_or_first` gives, which a read takes too. An edit that
/// stopped left its new Chapters beside the old, and this edit takes the
/// place of both.
///
/// The file's Chapters have to match the CRC-32 they start with. So has
/// each master inside them that the rows change.
///
/// Fails where the search of the file's end found Chapters and no
/// SeekHead lists others. An edit writes no element that only the search
/// found, so the list would stand beside those
pub(super) fn chapters_listed<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    rows: &[ChapterRow],
) -> Result<ListedChapters, Error> {
    let old: Vec<Placed> = editable(layout, id::CHAPTERS).collect();
    let listed = old.iter().find(|element| layout.is_listed(**element));
    let mut all = layout.all(id::CHAPTERS);
    if listed.is_none() && all.any(|element| layout.is_searched(element)) {
        return Err(refused(
            "the file has Chapters that only the search of its end found, which an edit in \
             place leaves as they are"
                .to_owned(),
        ));
    }

    let source = match listed.or(old.first()) {
        Some(element) => Some((*element, read_whole(input, *element, MOST_MASTER_BYTES)?)),
        None => None,
    };
    let of_source = source.as_ref().map_or(&[][..], |(_, data)| data.as_slice());
    if old.len() == 1 && chapters::rows_state_the_list_of(of_source, rows) {
        return Ok(ListedChapters {
            replacement: None,
            uids: chapters::uids(of_source),
            adds_bcp47: false,
        });
    }

    if let Some((element, data)) = &source {
        crc_holds_in(data, *element)?;
    }

    let data = chapters::data_of_rows(of_source, rows)?;
    if let Some((element, source)) = &source {
        chapters::changed_masters_match_their_crcs(source, &data, element.data_at())?;
    }

    // Chapters that no SeekHead lists would stay unlisted with the new
    // bytes written over them. Those a stopped edit left are such
    let is_listed = |(element, _): &(Placed, Vec<u8>)| layout.is_listed(*element);
    let unlisted = source.as_ref().is_some_and(|source| !is_listed(source));
    let header = match &source {
        Some((element, _)) => element.header.resized(data.len() as u64),
        None => Header::new(id::CHAPTERS, data.len() as u64),
    };

    Ok(ListedChapters {
        uids: chapters::uids(&data),
        adds_bcp47: chapters::adds_bcp47(of_source, &data),
        replacement: Some(Replacement {
            id: id::CHAPTERS,
            old,
            new: Some(NewElement {
                header,
                data: vec![Piece::Bytes(data)],
            }),
            listed_anew: unlisted && !layout.seek_heads.is_empty(),
        }),
    })
}

/// Every Chapters of the file that an edit may write, to turn into Voids
pub(super) fn chapters_dropped(layout: &Layout) -> Option<Replacement> {
    let old: Vec<Placed> = editable(layout, id::CHAPTERS).collect();

    (!old.is_empty()).then_some(Replacement {
        id: id::CHAPTERS,
        old,
        new: None,
        listed_anew: false,
    })
}
