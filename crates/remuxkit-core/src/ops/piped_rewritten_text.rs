use super::graph::Graph;
use crate::mux::TextCopy;
use crate::probe::{MediaInfo, subtitle_text_of};

/// The copy of the text of `source`, the file of `probe`, that ffmpeg reads
/// in place of the file. `graph` names it among the job's scratch files.
/// `None` where ffmpeg reads the file itself.
///
/// The probe says which file ffmpeg reads in a copy, and the read of the
/// file writes the copy as the probe read it (`text_for_ffmpeg`). A file
/// of which no copy can be made is refused before its job starts
/// (`IrregularLine::breaks_the_track`).
///
/// The copy is UTF-8, as ffmpeg reads a text in UTF-16 unlike mkvmerge.
/// Its reader of SubRip cuts each character that starts a line to its
/// first byte (`ff_text_peek_r8`, `libavformat/subtitles.c`). Its reader of
/// scripts ends a line at a surrogate without its pair, and reads a byte
/// after the last whole unit as a character [measured]
pub(super) fn text_copy_of(
    probe: &MediaInfo,
    source: usize,
    graph: &mut Graph,
) -> Option<TextCopy> {
    let container = &probe.container;
    let format = container.format.as_deref()?;
    let of = subtitle_text_of(format)?;
    if !container.text_read_from_a_copy {
        return None;
    }

    Some(TextCopy {
        path: graph.scratch_path(&format!("{source}.{format}")),
        of,
    })
}
