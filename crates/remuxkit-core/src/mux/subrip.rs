use std::time::Duration;

/// The bytes mkvmerge takes off both ends of each line of a SubRip cue.
/// mkvmerge keeps a vertical tab, a form feed and a no-break space there
const TRIMMED: [u8; 2] = *b" \t";

/// The text of a SubRip cue as mkvmerge writes it, from the cue as ffmpeg's
/// stream holds it. The cue lasts `lasts`. `None` for a cue that mkvmerge
/// leaves out.
///
/// ffmpeg ends each line with LF. mkvmerge ends each with CR LF, whatever
/// the file has.
///
/// mkvmerge takes spaces and tabs off both ends of each line. mkvmerge
/// leaves out the lines that are then empty at the cue's start and at its
/// end.
///
/// mkvmerge leaves out a cue without text and a cue that lasts no time.
/// ffmpeg gives no duration to a cue that ends where it starts. ffmpeg
/// gives none to a last cue that ends before it starts
pub(super) fn subrip_cue_as_mkvmerge_writes_it(
    text: &[u8],
    lasts: Option<Duration>,
) -> Option<Vec<u8>> {
    if lasts.is_none_or(|lasts| lasts.is_zero()) {
        return None;
    }

    let lines: Vec<&[u8]> = (text.split(|byte| *byte == b'\n'))
        .map(without_spaces_and_tabs_at_its_ends)
        .collect();
    let first = lines.iter().position(|line| !line.is_empty())?;
    let last = lines.iter().rposition(|line| !line.is_empty())?;
    let mut cue = Vec::with_capacity(text.len() + lines.len());
    for (place, line) in lines[first..=last].iter().enumerate() {
        if place > 0 {
            cue.extend_from_slice(b"\r\n");
        }
        cue.extend_from_slice(line);
    }

    Some(cue)
}

/// `line` without the spaces and tabs at its ends. mkvmerge takes them off
/// each line of a cue, and off the end of an SSA or ASS event
pub(super) fn without_spaces_and_tabs_at_its_ends(line: &[u8]) -> &[u8] {
    let kept = |byte: &u8| !TRIMMED.contains(byte);
    let start = line.iter().position(kept).unwrap_or(line.len());
    let end = line.iter().rposition(kept).map_or(start, |last| last + 1);

    &line[start..end]
}
