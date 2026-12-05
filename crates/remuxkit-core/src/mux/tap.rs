use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use muxkit::{BlockTimes, Packet, TrackEntry};

use super::MuxError;
use super::conversion::failed;
use crate::dovi::{Failure, retime_ivf_frames};
use crate::extract::{ExtractError, TrackExtraction, TrackFile, TrackWriter};

/// The CodecID of an AV1 track
const AV1_CODEC_ID: &[u8] = b"V_AV1";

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
    fitted: Option<Fitted>,
}

/// The IVF file of an AV1 encode, whose rate and frame times are fitted to
/// the frames' times at its end (`retime_ivf_frames`), as the IVF file of
/// an encode extracted alone is
struct Fitted {
    path: PathBuf,
    /// How a message names the track, after the word track
    label: String,
    /// The frame rate the fed track declares, a numerator and a denominator
    declared: Option<(u32, u32)>,
    /// The time of each frame written, in nanoseconds
    times: Vec<u64>,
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
            fitted: None,
        })
    }

    /// `open` for the track an encode writes. An AV1 track's IVF file takes
    /// the rate and the frame times that fit its frames' times at its end.
    /// The fed track declares the frame rate `declared`, which is tried
    /// first
    pub(super) fn open_encoded(
        path: &Path,
        label: &str,
        entry: &TrackEntry,
        declared: Option<(u32, u32)>,
    ) -> Result<Tap, MuxError> {
        let mut tap = Tap::open(path, label, entry, declared)?;
        if entry.child(muxkit::id::CODEC_ID) == Some(AV1_CODEC_ID) {
            tap.fitted = Some(Fitted {
                path: path.to_owned(),
                label: label.to_owned(),
                declared,
                times: Vec::new(),
            });
        }

        Ok(tap)
    }

    /// Writes `packet`, which the output has at `times`
    pub(super) fn write(&mut self, packet: &Packet<'_>, times: BlockTimes) -> Result<(), MuxError> {
        let mut written = *packet;
        written.time = times.time;
        written.duration = times.duration;
        if let Some(fitted) = &mut self.fitted {
            let nanos = u64::try_from(times.time.as_nanos()).unwrap_or(u64::MAX);
            fitted.times.push(nanos);
        }

        Ok(self.writer.write(&written)?)
    }

    /// Ends the file. Returns its warnings: those of an IVF file whose
    /// frames leave steps of its rate empty too. A failure to fit the IVF
    /// file's rate names the track
    pub(super) fn finish(self) -> Result<Vec<String>, MuxError> {
        let mut warnings = self.writer.finish()?;
        let Some(fitted) = self.fitted else {
            return Ok(warnings);
        };

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fitted.path)?;
        let empty = retime_ivf_frames(&mut file, fitted.declared, &fitted.times);
        let named = |failure| match failure {
            Failure::Stream(reason) => Failure::Stream(format!("track {}: {reason}", fitted.label)),
            failure => failure,
        };
        warnings.extend(
            empty
                .map_err(named)
                .map_err(failed)?
                .map(|empty| empty.warning(&fitted.path)),
        );

        Ok(warnings)
    }
}
