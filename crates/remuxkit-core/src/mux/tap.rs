use std::path::Path;

use muxkit::{BlockTimes, Packet, TrackEntry};

use super::MuxError;
use crate::extract::{ExtractError, TrackExtraction, TrackFile, TrackWriter};

impl From<ExtractError> for MuxError {
    fn from(error: ExtractError) -> MuxError {
        match error {
            ExtractError::Cancelled => MuxError::Cancelled,
            ExtractError::Io(error) => error.into(),
            other => MuxError::Failed(other.to_string()),
        }
    }
}

/// The file of one track of the output, written beside it from the packets
/// the output gets: a track's extraction where the mux changes the track's
/// times. Each packet goes into the file at the times the output's block
/// has, which lie on the output's ticks
pub(super) struct Tap {
    writer: TrackWriter,
}

impl Tap {
    /// Makes the file at `path` for the track messages name as `label`.
    /// `entry` is the entry that fits the track's packets, as its reader
    /// gives it. A track of an IVF file has its file's `ivf_rate`, a
    /// numerator and a denominator: the file written holds that rate, and
    /// counts each frame's time in its steps
    pub(super) fn open(
        path: &Path,
        label: &str,
        entry: &TrackEntry,
        ivf_rate: Option<(u32, u32)>,
    ) -> Result<Tap, MuxError> {
        let request = TrackExtraction {
            number: entry.number().unwrap_or_default(),
            label: label.to_owned(),
            path: path.to_owned(),
            file: TrackFile::OfCodec,
        };

        Ok(Tap {
            writer: TrackWriter::create(&request, entry, ivf_rate)?,
        })
    }

    /// Writes `packet`, which the output has at `times`
    pub(super) fn write(&mut self, packet: &Packet<'_>, times: BlockTimes) -> Result<(), MuxError> {
        let mut written = *packet;
        written.time = times.time;
        written.duration = times.duration;

        Ok(self.writer.write(&written)?)
    }

    /// Ends the file. Returns its warnings
    pub(super) fn finish(self) -> Result<Vec<String>, MuxError> {
        Ok(self.writer.finish()?)
    }
}
