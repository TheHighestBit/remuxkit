use super::subrip::without_spaces_and_tabs_at_its_ends;

/// The CodecID of an SSA script (the Matroska codec specifications)
const SSA: &str = "S_TEXT/SSA";

/// The CodecID of an ASS script (the Matroska codec specifications)
const ASS: &str = "S_TEXT/ASS";

/// The line that makes mkvmerge name a script ASS, in any case. A space or
/// a tab at either end makes it another line
const ASS_SCRIPT_TYPE: &[u8] = b"ScriptType: v4.00+";

/// How the styles section of an ASS script starts, in any case
const ASS_STYLES: &[u8] = b"[V4+ Styles]";

/// How the sections start that mkvmerge leaves out of the CodecPrivate, in
/// any case.
///
/// mkvmerge v100 attaches each font of a `[Fonts]` section that lies ahead
/// of `[Events]`, and nothing of one that follows it [measured]. remuxkit's
/// muxer attaches no font of a script. remuxkit's mkvmerge route attaches
/// none either, since it passes `--no-attachments`
pub(super) const LEFT_OUT_SECTIONS: [&[u8]; 2] = [b"[Fonts]", b"[Graphics]"];

/// How the sections start that mkvmerge keeps in the CodecPrivate, in any
/// case. A section of another name goes with the section ahead of it
pub(super) const KEPT_SECTIONS: [&[u8]; 4] = [
    b"[Script Info]",
    b"[V4 Styles]",
    b"[V4+ Styles]",
    b"[Events]",
];

/// How the section of a script's events starts, in any case
pub(super) const EVENTS: &[u8] = b"[Events]";

/// How the line starts that names the fields of a script's events, in any
/// case
const FORMAT: &[u8] = b"Format:";

/// The fields of an event after its first, in the order ffmpeg reads every
/// script's events in
pub(super) const FIELDS_AFTER_THE_FIRST: [&str; 9] = [
    "Start", "End", "Style", "Name", "MarginL", "MarginR", "MarginV", "Effect", "Text",
];

/// The first field of a script's events, as the `Format:` line of its
/// `[Events]` section names it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FirstEventField {
    /// ASS's first field
    Layer,
    /// SSA's first field
    Marked,
}

/// The CodecID mkvmerge gives the script whose header is `header`.
///
/// A script is ASS where a line is `ScriptType: v4.00+`, or where a line
/// starts the section `[V4+ Styles]`, either in any case. Every other
/// script is SSA, one without a ScriptType too
pub(super) fn ssa_codec_id(header: &[u8]) -> &'static str {
    let is_ass = lines(header).any(|line| {
        line.eq_ignore_ascii_case(ASS_SCRIPT_TYPE)
            || starts_with(without_spaces_and_tabs_at_its_ends(line), ASS_STYLES)
    });

    if is_ass { ASS } else { SSA }
}

/// A script's header as mkvmerge writes it in the CodecPrivate, from the
/// header as ffmpeg's stream holds it. Both hold every line of the script
/// but its events.
///
/// mkvmerge ends each line with CR LF. ffmpeg keeps the script's own line
/// ends.
///
/// mkvmerge leaves out the sections `[Fonts]` and `[Graphics]`, and every
/// section of another name that follows one of them.
///
/// mkvmerge reads an empty line after the script's last line end. ffmpeg's
/// header ends with that line end where the script's last line is not an
/// event. The header of a script that ends with an event takes the empty
/// line too. mkvmerge leaves it out where that event has no line end, and
/// where it ends with a CR alone [measured]
pub(super) fn ssa_header_as_mkvmerge_writes_it(header: &[u8]) -> Vec<u8> {
    let mut written = Vec::with_capacity(header.len() + header.len() / 16);
    let mut left_out = false;
    for line in lines(header) {
        let named = without_spaces_and_tabs_at_its_ends(line);
        if LEFT_OUT_SECTIONS
            .iter()
            .any(|name| starts_with(named, name))
        {
            left_out = true;
        } else if KEPT_SECTIONS.iter().any(|name| starts_with(named, name)) {
            left_out = false;
        }

        if !left_out {
            written.extend_from_slice(line);
            written.extend_from_slice(b"\r\n");
        }
    }

    written
}

/// Whether `line`, a line of a script without its line end, starts one of
/// the sections `KEPT_SECTIONS` and `LEFT_OUT_SECTIONS` name. The muxer's
/// reads of a script find a section so
pub(crate) fn starts_a_named_section(line: &[u8]) -> bool {
    let named = without_spaces_and_tabs_at_its_ends(line);
    let mut sections = KEPT_SECTIONS.iter().chain(&LEFT_OUT_SECTIONS);

    sections.any(|section| starts_with(named, section))
}

/// The first field of the events of the script whose header is `header`,
/// by the `Format:` line of its `[Events]` section. The header may hold
/// the events too.
///
/// ffmpeg reads the fields of every script's events in ASS's order, and
/// takes the first for the layer. mkvmerge reads them by the line. A
/// script whose line names other fields fails, and the failure quotes the
/// line. A script without the line is read in ASS's order. mkvmerge
/// refuses such a script
pub(crate) fn first_event_field(header: &[u8]) -> Result<FirstEventField, String> {
    let mut in_events = false;
    let mut format = None;
    for line in lines(header) {
        let named = without_spaces_and_tabs_at_its_ends(line);
        if named.starts_with(b"[") {
            in_events = starts_with(named, EVENTS);
        } else if in_events && starts_with(named, FORMAT) {
            format = Some(named);
            break;
        }
    }
    let Some(format) = format else {
        return Ok(FirstEventField::Layer);
    };

    first_field_in_ffmpegs_order(&format[FORMAT.len()..]).ok_or_else(|| {
        format!(
            "ffmpeg reads the script's events in another order of fields than its line `{}`",
            String::from_utf8_lossy(format)
        )
    })
}

/// The first field of events whose fields are `names`, the text of a
/// `Format:` line after its colon, where ffmpeg reads the fields in that
/// order: ASS's, or SSA's with Marked first. `None` for another order. The
/// blanks around a name and its case are not read
pub(crate) fn first_field_in_ffmpegs_order(names: &[u8]) -> Option<FirstEventField> {
    let names = String::from_utf8_lossy(names);
    let names: Vec<&str> = names
        .split(',')
        .map(|name| name.trim_matches([' ', '\t']))
        .collect();
    let after_the_first = names.get(1..).is_some_and(|after| {
        let mut pairs = after.iter().zip(FIELDS_AFTER_THE_FIRST);
        after.len() == FIELDS_AFTER_THE_FIRST.len()
            && pairs.all(|(name, read)| name.eq_ignore_ascii_case(read))
    });
    let first = match names[0] {
        name if name.eq_ignore_ascii_case("Layer") => Some(FirstEventField::Layer),
        name if name.eq_ignore_ascii_case("Marked") => Some(FirstEventField::Marked),
        _ => None,
    };

    first.filter(|_| after_the_first)
}

/// An event of a script as mkvmerge writes it in a block, from the event
/// as ffmpeg's stream holds it: `ReadOrder,Layer,Style,Name,MarginL,
/// MarginR,MarginV,Effect,Text`. The script's events have `first` as their
/// first field.
///
/// mkvmerge takes spaces and tabs off the event's end.
///
/// mkvmerge writes the layer of a script whose first field is Marked, as
/// SSA's is, empty. ffmpeg writes the number the field starts with: 0 for
/// `Marked=0`
pub(super) fn ssa_event_as_mkvmerge_writes_it(event: &[u8], first: FirstEventField) -> Vec<u8> {
    // ffmpeg's event starts with its read order, so only its end has
    // blanks
    let event = without_spaces_and_tabs_at_its_ends(event);
    let mut commas = event.iter().enumerate().filter(|(_, byte)| **byte == b',');
    let layer = commas.next().zip(commas.next());
    match (first, layer) {
        (FirstEventField::Marked, Some(((read_order, _), (layer, _)))) => {
            [&event[..=read_order], &event[layer..]].concat()
        }
        _ => event.to_vec(),
    }
}

/// The lines of `text`, each without its line end. Text that ends with a
/// line end has an empty line after it
fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    (text.split(|byte| *byte == b'\n')).map(without_line_end)
}

/// `line` without the CRs ahead of its LF. mkvmerge ends a line at a run of
/// CRs and an LF, where the script's first line end holds an LF
/// (`mm_text_io_c::getline`)
fn without_line_end(line: &[u8]) -> &[u8] {
    let crs = line.iter().rev().take_while(|byte| **byte == b'\r').count();

    &line[..line.len() - crs]
}

/// Whether `line` starts with `start`, in any case
pub(super) fn starts_with(line: &[u8], start: &[u8]) -> bool {
    line.get(..start.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(start))
}
