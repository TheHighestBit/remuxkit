use super::graph::Graph;
use crate::mux::TextCopy;
use crate::probe::{MediaInfo, TextEncoding};

/// The format, as ffprobe names it, of SSA and ASS scripts
const SSA_FORMAT: &str = "ass";

/// The copy of the text of `source`, the file of `probe`, that ffmpeg reads
/// in place of the file. `graph` names it among the job's scratch files.
/// `None` where ffmpeg reads the file itself.
///
/// ffmpeg reads a text in UTF-16 unlike mkvmerge. Its reader of SubRip cuts
/// each character that starts a line to its first byte (`ff_text_peek_r8`,
/// `libavformat/subtitles.c`). Its reader of scripts ends a line at a
/// surrogate without its pair, and reads a byte after the last whole unit
/// as a character [measured]. The copy is UTF-8.
///
/// ffmpeg reads the fields of a script's events by their place. mkvmerge
/// reads them by the script's `Format:` lines. The copy has them in
/// ffmpeg's order
pub(super) fn text_copy_of(
    probe: &MediaInfo,
    source: usize,
    graph: &mut Graph,
) -> Option<TextCopy> {
    let container = &probe.container;
    let format = container.format.as_deref()?;
    let from_utf16 = container.text_encoding == Some(TextEncoding::Utf16);
    let reordered = format == SSA_FORMAT && container.ssa_events_reordered;
    if !from_utf16 && !reordered {
        return None;
    }

    Some(TextCopy {
        path: graph.scratch_path(&format!("{source}.{format}")),
        from_utf16,
        ssa_events_reordered: reordered,
    })
}

/// Whether the file of `probe` is an SSA or ASS script whose events name
/// their fields in another order than ffmpeg reads them in, and cannot be
/// put into ffmpeg's order (`ssa_script_in_ffmpegs_order`). mkvmerge reads
/// such a script's events by its `Format:` lines
pub(super) fn ssa_events_cannot_be_put_in_ffmpegs_order(probe: &MediaInfo) -> bool {
    let container = &probe.container;
    let script = container.format.as_deref() == Some(SSA_FORMAT);

    script && container.ssa_events_reordered && !container.ssa_events_rewritable
}
