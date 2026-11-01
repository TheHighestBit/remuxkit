use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

use super::super::attachments::{AddedFile, AttachmentEdits};
use super::super::ebml::{Header, readable_children, uint_child};
use super::super::id;
use super::super::identify::{read_children, read_fields};
use super::super::layout::Layout;
use super::{BUFFER, Copier, Error};

/// A CRC-32 element whose value is written once its data is
const CRC_PLACEHOLDER: [u8; 6] = [0xBF, 0x84, 0, 0, 0, 0];

/// An AttachedFile of the source, read without its data
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SourceFile {
    /// Where the element starts in the file
    at: u64,
    /// The bytes it takes, its header included
    length: u64,
    uid: Option<u64>,
}

/// The source's attachments, found before the copy writes anything
#[derive(Debug, Default)]
pub(super) struct SourceAttachments {
    /// In file order
    files: Vec<SourceFile>,
    /// Where each Attachments element starts in the Segment's data
    elements: Vec<u64>,
    /// The first Attachments element has a CRC-32
    crc: bool,
    /// The output's Attachments is placed
    pub(super) placed: bool,
}

impl SourceAttachments {
    /// The attachments of the file `input` reads, wherever they lie: before
    /// the first cluster, listed by any SeekHead, or near the end of a file
    /// without one
    pub(super) fn find(input: &mut BufReader<File>) -> Result<SourceAttachments, Error> {
        let layout = Layout::read(input)?;
        let segment_data = layout.segment.data_at();
        let mut found = SourceAttachments::default();
        for element in layout.all(id::ATTACHMENTS) {
            let first = found.elements.is_empty();
            found.elements.push(element.at - segment_data);
            let children = read_children(input, element)?;
            found.crc |= first && children.first().is_some_and(|c| c.header.id == id::CRC_32);
            for child in children {
                if child.header.id != id::ATTACHED_FILE {
                    continue;
                }

                let fields = read_fields(input, child, &[id::FILE_DATA])?;
                let uid = uint_child(&readable_children(&fields.kept), id::FILE_UID)?;
                let size = child.header.size.unwrap_or_default();
                found.files.push(SourceFile {
                    at: child.at,
                    length: child.header.len() as u64 + size,
                    uid,
                });
            }
        }

        Ok(found)
    }
}

impl Copier {
    /// Steps over a source Attachments met in file order. One the copy did
    /// not find before it wrote its own is left out with a warning. No
    /// reader of the source finds its files either
    pub(super) fn attachments_met(&mut self, header: Header, at: u64) -> Result<(), Error> {
        if !self.source_attachments.elements.contains(&at) {
            self.warnings.push(
                "the source has Attachments after its clusters that no SeekHead lists, which the \
                 copy leaves out"
                    .to_owned(),
            );
        }

        self.skip(header)
    }

    /// Writes the output's Attachments after the Void that follows Tracks,
    /// when the copy edits them. Each file goes from its source to the
    /// output in parts
    pub(super) fn place_attachments(&mut self) -> Result<(), Error> {
        let Some(edits) = self.attachments.clone() else {
            return Ok(());
        };
        if self.source_attachments.placed {
            return Ok(());
        }

        self.source_attachments.placed = true;
        // a Void of the source's that `room` keeps goes first
        if let Some((header, _)) = self.pending
            && header.id == id::VOID
        {
            self.pending = None;
            self.pass_element(header)?;
        }

        if !self.held.is_empty() {
            return Err(Error::Format(
                "the source has Tracks after a cluster, where its attachments cannot follow"
                    .to_owned(),
            ));
        }

        let kept = kept_files(&edits, &self.source_attachments.files);
        let mut taken: HashSet<u64> = edits.kept.iter().copied().collect();
        let added = (edits.added.iter())
            .map(|added| AddedFile::open(added, &mut taken))
            .collect::<Result<Vec<_>, _>>()?;
        if kept.is_empty() && added.is_empty() {
            return Ok(());
        }

        let crc = self.source_attachments.crc;
        let added_length: u64 = added.iter().map(AddedFile::element_length).sum();
        let kept_length: u64 = kept.iter().map(|file| file.length).sum();
        let crc_length = if crc { CRC_PLACEHOLDER.len() as u64 } else { 0 };
        let mut header = Vec::new();
        Header::new(id::ATTACHMENTS, crc_length + added_length + kept_length).write(&mut header);
        self.note(id::ATTACHMENTS);
        self.write(&header)?;

        let crc_at = self.written;
        if crc {
            self.write(&CRC_PLACEHOLDER)?;
        }

        let mut hasher = crc32fast::Hasher::new();
        for mut file in added {
            hasher.update(&file.head);
            self.write(&file.head)?;
            stream(&mut file.file, &mut self.output, file.length, &mut hasher)?;
            self.written += file.length;
        }

        let back = self.input.stream_position()?;
        for file in kept {
            self.input.seek(SeekFrom::Start(file.at))?;
            stream(&mut self.input, &mut self.output, file.length, &mut hasher)?;
            self.written += file.length;
        }
        self.input.seek(SeekFrom::Start(back))?;

        if crc {
            // past the CRC-32's ID and size
            self.output.seek(SeekFrom::Start(crc_at + 2))?;
            self.output.write_all(&hasher.finalize().to_le_bytes())?;
            self.output.seek(SeekFrom::Start(self.written))?;
        }

        Ok(())
    }
}

/// Copies `length` bytes of `from` to `to`, `hasher` taking each part. A
/// source that ends first fails
fn stream(
    from: &mut impl Read,
    to: &mut impl Write,
    length: u64,
    hasher: &mut crc32fast::Hasher,
) -> Result<(), Error> {
    let mut part = vec![0; BUFFER.min(length as usize)];
    let mut left = length;
    while left > 0 {
        let wanted = part.len().min(left as usize);
        let read = from.read(&mut part[..wanted])?;
        if read == 0 {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "an attached file ends before its length",
            )));
        }

        hasher.update(&part[..read]);
        to.write_all(&part[..read])?;
        left -= read as u64;
    }

    Ok(())
}

/// The files of `source` that `edits` keeps
fn kept_files(edits: &AttachmentEdits, source: &[SourceFile]) -> Vec<SourceFile> {
    let kept = |file: &&SourceFile| file.uid.is_some_and(|uid| edits.kept.contains(&uid));

    source.iter().filter(kept).copied().collect()
}
