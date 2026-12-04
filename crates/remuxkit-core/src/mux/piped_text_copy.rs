use std::path::{Path, PathBuf};

use super::MuxError;
use super::piped_scratch::scratch_of_read;
use super::ssa_event_order::ssa_script_in_ffmpegs_order;
use super::utf16::utf8_of_utf16;

/// A copy of a text subtitle file that ffmpeg reads in place of the file.
/// The plan names it among the job's scratch files, and the read of the
/// file writes it
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextCopy {
    pub(crate) path: PathBuf,
    /// Whether the file is UTF-16 behind its byte order mark. The copy is
    /// UTF-8 (`utf8_of_utf16`)
    pub(crate) from_utf16: bool,
    /// Whether the file is a script whose events the copy puts into the
    /// order ffmpeg reads them in (`ssa_script_in_ffmpegs_order`)
    pub(crate) ssa_events_reordered: bool,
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
/// as the plan read it: a text without a mark of UTF-16, or a script whose
/// events cannot be put into the order ffmpeg reads them in
pub(super) fn write_text_copy(source: &Path, copy: &TextCopy) -> Result<WrittenTextCopy, MuxError> {
    let text = std::fs::read(source)?;
    let text = match copy.from_utf16 {
        true => utf8_of_utf16(&text).ok_or_else(|| {
            MuxError::Failed("the text has no byte order mark of UTF-16".to_owned())
        })?,
        false => text,
    };
    let (text, format_lines) = match copy.ssa_events_reordered {
        true => {
            let reordered = ssa_script_in_ffmpegs_order(&text).map_err(MuxError::Failed)?;
            (reordered.script, reordered.format_lines)
        }
        false => (text, Vec::new()),
    };
    // a write that fails midway leaves a file, which the drop removes
    let written = WrittenTextCopy {
        path: copy.path.clone(),
        format_lines,
    };
    std::fs::write(&written.path, text).map_err(|error| {
        MuxError::Failed(format!("the copy of the text was not written: {error}"))
    })?;

    Ok(written)
}
