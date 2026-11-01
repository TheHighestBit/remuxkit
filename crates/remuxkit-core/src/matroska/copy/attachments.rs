use std::io::{Seek, SeekFrom};

use super::super::attachments::{attached_files, attachments_element};
use super::super::ebml::{Header, children};
use super::super::id;
use super::{Copier, Error, read_data};

/// What the copy holds of the source's attachments while it edits them
#[derive(Debug, Default)]
pub(super) struct SourceAttachments {
    /// The source's AttachedFile elements read so far
    pub(super) files: Vec<Vec<u8>>,
    /// Where the Attachments elements read so far are in the Segment
    pub(super) read: Vec<u64>,
    /// The first one read has a CRC-32
    pub(super) crc: bool,
    /// The output's Attachments is placed
    pub(super) placed: bool,
}

impl Copier {
    /// Reads a source Attachments met in file order. One met after the
    /// output's Attachments is placed fails
    pub(super) fn attachments_met(&mut self, header: Header, at: u64) -> Result<(), Error> {
        if self.source_attachments.read.contains(&at) {
            return self.skip(header);
        }

        if self.source_attachments.placed {
            return Err(Error::Format(
                "the source has Attachments after its clusters that no SeekHead lists".to_owned(),
            ));
        }

        let data = read_data(&mut self.input, header)?;
        self.read_attachments(at, &data)
    }

    /// Takes the AttachedFile elements of the source's Attachments at `at`
    pub(super) fn read_attachments(&mut self, at: u64, data: &[u8]) -> Result<(), Error> {
        let source = &mut self.source_attachments;
        if source.read.is_empty() {
            let first = children(data)?.first().map(|c| c.header.id);
            source.crc = first == Some(id::CRC_32);
        }

        source.read.push(at);
        source.files.extend(attached_files(data)?);
        Ok(())
    }

    /// Writes the output's Attachments after the Void that follows Tracks,
    /// when the copy edits them. The source's Attachments come from its
    /// SeekHeads and from the elements before the first cluster
    pub(super) fn place_attachments(&mut self) -> Result<(), Error> {
        if self.attachments.is_none() || self.source_attachments.placed {
            return Ok(());
        }

        self.read_listed()?;
        self.read_attachments_before_clusters()?;

        // a Void of the source's that `room` keeps goes first
        if let Some((header, _)) = self.pending
            && header.id == id::VOID
        {
            self.pending = None;
            self.pass_element(header)?;
        }

        let (Some(edits), source) = (&self.attachments, &self.source_attachments) else {
            return Ok(());
        };
        if let Some(element) = attachments_element(edits, &source.files, source.crc)? {
            let header = Header::parse(&element)?;
            self.place(header, element[header.len()..].to_vec())?;
        }

        self.source_attachments.placed = true;
        Ok(())
    }

    /// Reads each Attachments between the input's position and the first
    /// cluster. The input is back where it was after
    fn read_attachments_before_clusters(&mut self) -> Result<(), Error> {
        let back = self.input.stream_position()?;
        let from = match self.pending {
            Some((_, at)) => self.segment_start + at,
            None => back,
        };

        self.input.seek(SeekFrom::Start(from))?;
        loop {
            let at = self.input.stream_position()?;
            if self.segment_end.is_some_and(|end| at >= end) {
                break;
            }

            let Some(header) = Header::read(&mut self.input).ok().flatten() else {
                break;
            };
            let at = at - self.segment_start;
            match header.id {
                id::CLUSTER => break,
                id::ATTACHMENTS if !self.source_attachments.read.contains(&at) => {
                    let data = read_data(&mut self.input, header)?;
                    self.read_attachments(at, &data)?;
                }
                _ if header.size.is_none() => break,
                _ => self.skip(header)?,
            }
        }

        self.input.seek(SeekFrom::Start(back))?;
        Ok(())
    }
}
