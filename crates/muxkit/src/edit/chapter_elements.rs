use std::io::{BufReader, Read, Seek};

use super::super::chapters::{self, ChapterRow, ChapterUids};
use super::super::check::crc_holds_in;
use super::super::ebml::Header;
use super::super::id;
use super::super::layout::{Layout, Placed};
use super::super::{Chapters, Error};
use super::elements::{MOST_MASTER_BYTES, NewElement, Replacement, editable, read_whole};
use super::refused;
use super::writes::Piece;

/// What an edit makes of a file's Chapters
pub(super) struct ChangedChapters {
    /// `None` where the file holds already what the edit writes
    pub(super) replacement: Option<Replacement>,
    /// The editions and the chapters the file then holds
    pub(super) uids: ChapterUids,
    /// Whether the edit writes a ChapLanguageBCP47 that the file's
    /// chapters do not hold
    pub(super) adds_bcp47: bool,
}

/// The Chapters of a file as an edit finds them
struct FoundChapters {
    /// Every Chapters the edit may write, in file order
    old: Vec<Placed>,
    /// The file's Chapters, with their data. Where the file has several,
    /// they are the ones `Layout::listed_or_first` gives, which a read
    /// takes too. An edit that stopped left its new Chapters beside the
    /// old
    source: Option<(Placed, Vec<u8>)>,
}

impl FoundChapters {
    /// Fails where the search of the file's end found Chapters and no
    /// SeekHead lists others. An edit writes no element that only the
    /// search found, so its Chapters would stand beside those
    fn read<R: Read + Seek>(
        input: &mut BufReader<R>,
        layout: &Layout,
    ) -> Result<FoundChapters, Error> {
        let old: Vec<Placed> = editable(layout, id::CHAPTERS).collect();
        let listed = old.iter().find(|element| layout.is_listed(**element));
        let mut all = layout.all(id::CHAPTERS);
        if listed.is_none() && all.any(|element| layout.is_searched(element)) {
            return Err(refused(
                "the file has Chapters that only the search of its end found, which an edit \
                 in place leaves as they are"
                    .to_owned(),
            ));
        }

        let source = match listed.or(old.first()) {
            Some(element) => Some((*element, read_whole(input, *element, MOST_MASTER_BYTES)?)),
            None => None,
        };

        Ok(FoundChapters { old, source })
    }

    /// The data of the file's Chapters. Empty for a file without any
    fn data(&self) -> &[u8] {
        (self.source.as_ref()).map_or(&[], |(_, data)| data.as_slice())
    }

    /// What an edit makes of a file that holds already what it writes
    fn unchanged(&self) -> ChangedChapters {
        ChangedChapters {
            replacement: None,
            uids: chapters::uids(self.data()),
            adds_bcp47: false,
        }
    }

    /// One Chapters of `data` in place of every Chapters the edit may
    /// write
    fn replaced_by(self, layout: &Layout, data: Vec<u8>) -> ChangedChapters {
        // Chapters that no SeekHead lists would stay unlisted with the new
        // bytes written over them. Those a stopped edit left are such
        let is_listed = |(element, _): &(Placed, Vec<u8>)| layout.is_listed(*element);
        let unlisted = self
            .source
            .as_ref()
            .is_some_and(|source| !is_listed(source));
        let header = match &self.source {
            Some((element, _)) => element.header.resized(data.len() as u64),
            None => Header::new(id::CHAPTERS, data.len() as u64),
        };

        ChangedChapters {
            uids: chapters::uids(&data),
            adds_bcp47: chapters::adds_bcp47(self.data(), &data),
            replacement: Some(Replacement {
                id: id::CHAPTERS,
                old: self.old,
                new: Some(NewElement {
                    header,
                    data: vec![Piece::Bytes(data)],
                }),
                listed_anew: unlisted && !layout.seek_heads.is_empty(),
            }),
        }
    }
}

/// One Chapters of `rows` in place of every Chapters the edit may write.
/// `rows` hold one row at least.
///
/// The rows are written over the file's Chapters as `Chapters::of_rows`
/// writes them. Those have to match the CRC-32 they start with. So has
/// each master inside them that the rows change
pub(super) fn chapters_listed<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    rows: &[ChapterRow],
) -> Result<ChangedChapters, Error> {
    let found = FoundChapters::read(input, layout)?;
    if found.old.len() == 1 && chapters::rows_state_the_list_of(found.data(), rows) {
        return Ok(found.unchanged());
    }

    if let Some((element, data)) = &found.source {
        crc_holds_in(data, *element)?;
    }

    let data = chapters::data_of_rows(found.data(), rows)?;
    if let Some((element, source)) = &found.source {
        chapters::changed_masters_match_their_crcs(source, &data, element.data_at())?;
    }

    Ok(found.replaced_by(layout, data))
}

/// `chapters` in place of every Chapters the edit may write. `chapters`
/// hold one edition at least.
///
/// Nothing of the file's Chapters is written again. So they are not held
/// to their CRC-32, as the Chapters that `chapters_dropped` takes away are
/// not. Where they start with a CRC-32, the new ones start with the
/// CRC-32 of their own data
pub(super) fn chapters_replaced<R: Read + Seek>(
    input: &mut BufReader<R>,
    layout: &Layout,
    chapters: &Chapters,
) -> Result<ChangedChapters, Error> {
    let found = FoundChapters::read(input, layout)?;
    let data = chapters::checked_as(found.data(), chapters.data().to_vec());
    if found.old.len() == 1 && found.data() == data {
        return Ok(found.unchanged());
    }

    Ok(found.replaced_by(layout, data))
}

/// Every Chapters of the file that an edit may write, turned into Voids
pub(super) fn chapters_dropped(layout: &Layout) -> ChangedChapters {
    let old: Vec<Placed> = editable(layout, id::CHAPTERS).collect();
    let replacement = (!old.is_empty()).then_some(Replacement {
        id: id::CHAPTERS,
        old,
        new: None,
        listed_anew: false,
    });

    ChangedChapters {
        replacement,
        uids: ChapterUids::default(),
        adds_bcp47: false,
    }
}
