use std::path::{Path, PathBuf};

use super::MuxError;
use super::piped_scratch::scratch_of_read;
use crate::probe::{SubtitleText, text_for_ffmpeg};

/// A copy of a text subtitle file that ffmpeg reads in place of the file
/// (`text_for_ffmpeg`). The plan names it among the job's scratch files,
/// and the read of the file writes it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextCopy {
    pub(crate) path: PathBuf,
    /// What the file is
    pub(crate) of: SubtitleText,
}

impl TextCopy {
    /// The copy for the read of the file that is `nth` of its reads. Each
    /// read writes a copy of its own (`scratch_of_read`)
    pub(crate) fn of_read(&self, nth: usize) -> TextCopy {
        TextCopy {
            path: scratch_of_read(&self.path, nth),
            ..self.clone()
        }
    }
}

/// A copy that a read wrote. It is removed once it is dropped
pub(super) struct WrittenTextCopy {
    path: PathBuf,
    format_lines: Vec<Vec<u8>>,
}

impl WrittenTextCopy {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The script's own `Format:` lines of `[Events]`, where the copy has
    /// lines in ffmpeg's order in their place. Empty for a copy whose
    /// events are as the file has them
    pub(super) fn format_lines(&self) -> &[Vec<u8>] {
        &self.format_lines
    }
}

impl Drop for WrittenTextCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Writes `copy` of the text file at `source`. Fails where the file is not
/// as the plan read it: one whose track would be broken
/// (`IrregularLine::breaks_the_track`)
pub(super) fn write_text_copy(source: &Path, copy: &TextCopy) -> Result<WrittenTextCopy, MuxError> {
    let file = std::fs::read(source)?;
    let read = text_for_ffmpeg(&file, copy.of)
        .map_err(|line| MuxError::Failed(format!("the text cannot be used, {line}")))?;
    // a write that fails midway leaves a file, which the drop removes
    let written = WrittenTextCopy {
        path: copy.path.clone(),
        format_lines: read.format_lines,
    };
    std::fs::write(&written.path, [read.mark, &read.text].concat()).map_err(|error| {
        MuxError::Failed(format!("the copy of the text was not written: {error}"))
    })?;

    Ok(written)
}
