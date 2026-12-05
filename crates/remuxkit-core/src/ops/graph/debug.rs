use std::ffi::OsString;
use std::fmt;
use std::path::Path;

use muxkit::copy::CopyEdits;
use muxkit::{
    BlockAdditionMapping, CodecPrivateEdit, EntryEdits, InPlaceEdits, MappingEdits, OutputTrack,
};
use petgraph::dot::Dot;

use super::{Graph, Node};
use crate::dovi::{Carry, Conversion, Generate, GpuStreamPass, ShotPeakSource, StreamFormat};
use crate::extract::SourceContainer;
use crate::fel::bake::Bake;
use crate::gpu_stream::GpuStreamPatch;
use crate::hdr10plus_measure::{MeasuredPicture, Measurement};
use crate::mux::{BakedStream, Baking, Mux, Source};
use crate::ops::Step;
use crate::probe::Level6;
use crate::spec::{DolbyVision, Edit, Hdr10Plus, RpuSource, TrackFlag, TrackRef, VideoCodec};

/// Verbose Node representation for debugging purposes.
impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", step_label(&self.step))?;
        field(f, "reads", self.reads.iter().map(|p| p.display()))?;
        field(f, "writes", self.writes.iter().map(|p| p.display()))?;
        field(f, "rewrites", self.rewrites.iter().map(|p| p.display()))?;

        match &self.step {
            Step::Extract(extraction) => {
                if let SourceContainer::Mp4 { moved_nanos } = extraction.container {
                    field(f, "mp4 move", [format!("{moved_nanos} ns")])?;
                }
                let tracks = (extraction.tracks.iter())
                    .map(|t| format!("{} -> {}", t.label, t.path.display()));
                field(f, "tracks", tracks)?;
                let attachments = (extraction.attachments.iter())
                    .map(|a| format!("{} -> {}", a.place, a.path.display()));
                field(f, "attachments", attachments)
            }
            Step::ExtractThroughFfmpeg { args, .. } | Step::Remux { args } => {
                field(f, "args", self.arg_lines(args))
            }
            Step::EditInPlace(edit) => field(f, "edits", in_place_edit_lines(&edit.edits)),
            Step::Mux(mux) => {
                field(f, "mux", mux_lines(mux))?;
                for (place, track) in mux.tracks.iter().enumerate() {
                    let Some(conversion) = &track.conversion else {
                        continue;
                    };
                    field(f, "converted", [format!("track {}", place + 1)])?;
                    conversion_fields(f, conversion)?;
                    field(f, "mappings", mapping_lines(&conversion.mappings))?;
                }

                for encoding in mux.encodings() {
                    let file = file_prefix(encoding.fed_source);
                    field(
                        f,
                        "ffmpeg",
                        [format!("fed track {file}{}", encoding.fed_number)],
                    )?;
                    let derived = encoding.derived.iter().map(|n| format!("track {n}"));
                    field(f, "derived", derived)?;
                    field(f, "args", self.encode_lines(&encoding.run.args))?;
                    if let Some(rewrap) = &encoding.run.rewrap {
                        field(f, "rewrap", self.encode_lines(rewrap))?;
                    }
                    if let Some(patch) = &encoding.gpu_stream_patch {
                        field(f, "patch", gpu_stream_patch_lines(patch))?;
                    }
                    if let Some((rate, scale)) = encoding.ivf_rate {
                        field(f, "ivf rate", [format!("{rate}/{scale}")])?;
                    }
                    if let Some(carry) = &encoding.carry {
                        carry_fields(f, carry)?;
                        field(f, "mappings", carry.mappings.iter().map(added_mapping_line))?;
                    }
                }

                for baking in mux.bakings() {
                    baking_fields(f, baking)?;
                }

                Ok(())
            }
            Step::Encode { args, .. } => field(f, "args", self.encode_lines(args)),
            Step::Convert(c) => {
                conversion_fields(f, c)?;
                written_stream_fields(f, c)
            }
            Step::Carry(carry) => carry_fields(f, carry),
            Step::PatchGpuStream(pass) => gpu_stream_pass_fields(f, pass),
            Step::Rewrite(rewrite) => {
                let edits = &rewrite.edits;
                let tracks = edits.tracks.iter().map(|track| match track {
                    OutputTrack::Kept(t) => {
                        let converted = if t.rewritten { ", converted" } else { "" };
                        format!("{} uid {}{converted}", t.number, t.uid)
                    }
                    OutputTrack::Spliced(t) => {
                        let uid = (t.uid)
                            .map_or_else(|| "derived".to_owned(), |uid| format!("uid {uid}"));
                        format!("encode {} of {}, {uid}", t.number, t.from)
                    }
                });
                field(f, "tracks", tracks)?;
                if edits.drop_chapters {
                    field(f, "chapters", ["dropped"])?;
                }
                field(f, "edits", copy_edit_lines(edits))?;

                for c in &rewrite.conversions {
                    conversion_fields(f, c)?;
                    let mut kept = edits.tracks.iter().filter_map(OutputTrack::kept);
                    if let Some(track) = kept.find(|t| Some(t.number) == c.track) {
                        entry_edit_fields(f, &track.mappings, track.codec_private)?;
                    }
                }

                for carry in &rewrite.carries {
                    carry_fields(f, carry)?;
                    let mut spliced = edits.tracks.iter().filter_map(OutputTrack::spliced);
                    if let Some(track) = spliced.find(|t| t.from == carry.track) {
                        let added = track.mappings.iter().map(added_mapping_line);
                        field(f, "mappings", added)?;
                    }
                }

                for encoding in &rewrite.encodes {
                    field(f, "ffmpeg", [format!("fed track {}", encoding.fed)])?;
                    field(f, "args", self.encode_lines(&encoding.args))?;
                    if let Some(rewrap) = &encoding.rewrap {
                        field(f, "rewrap", self.encode_lines(rewrap))?;
                    }
                    if let Some(patch) = &encoding.gpu_stream_patch {
                        field(f, "patch", gpu_stream_patch_lines(patch))?;
                    }
                }

                Ok(())
            }
            Step::Generate { generate, .. } => field(f, "generate", generate_lines(generate)),
            Step::MeasureHdr10Plus(measurement) => measurement_fields(f, measurement),
            Step::Bake(bake) => bake_fields(f, self, bake),
            #[cfg(test)]
            Step::Script { script } => field(f, "script", [script]),
        }
    }
}

impl Node {
    /// The arguments with a line for each option and its values. A file
    /// the tool reads gets its own line unless it is an option's value.
    /// The `--no-` options take no value
    fn arg_lines(&self, args: &[OsString]) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let (mut starts_line, mut takes_value) = (true, false);
        for arg in args {
            let text = self.named(arg);
            let option = text.starts_with("--");
            let file = !takes_value
                && self
                    .reads
                    .iter()
                    .chain(&self.rewrites)
                    .any(|p| p.as_os_str() == arg);

            match lines.last_mut() {
                Some(line) if !starts_line && !option && !file => {
                    line.push(' ');
                    line.push_str(&text);
                }
                _ => lines.push(text),
            }
            starts_line = file;
            takes_value = option && !arg.to_string_lossy().starts_with("--no-");
        }

        lines
    }

    /// ffmpeg's arguments as the rows the `args` field prints. The first
    /// row holds the input and its options. Each `-map` starts a row with
    /// one encode's options. Each `-map_metadata` starts a row with one
    /// output's options and its path
    fn encode_lines(&self, args: &[OsString]) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        for arg in args {
            let text = self.named(arg);
            match lines.last_mut() {
                Some(line) if !matches!(text.as_str(), "-map" | "-map_metadata") => {
                    line.push(' ');
                    line.push_str(&text);
                }
                _ => lines.push(text),
            }
        }

        lines
    }

    /// `arg` with a path the step touches cut to the file's name. The
    /// path may follow an `id:` prefix. The fields above list it whole
    fn named(&self, arg: &OsString) -> String {
        let text = arg.to_string_lossy();
        let touched = self.reads.iter().chain(&self.writes).chain(&self.rewrites);
        for path in touched {
            if let Some(prefix) = text.strip_suffix(path.to_string_lossy().as_ref())
                && (prefix.is_empty() || prefix.ends_with(':'))
            {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                return format!("{prefix}{name}");
            }
        }

        text.into_owned()
    }
}

fn conversion_fields(f: &mut fmt::Formatter<'_>, c: &Conversion) -> fmt::Result {
    let track = c.track.map(|n| format!(", track {n}"));
    field(
        f,
        "stream",
        [format!("{:?}{}", c.format, track.unwrap_or_default())],
    )?;
    if c.format == StreamFormat::Mp4 {
        field(f, "mp4 move", [format!("{} ns", c.moved_nanos)])?;
    }
    if let Some(dolby_vision) = &c.dolby_vision {
        field(f, "dolby vision", dolby_vision_lines(dolby_vision))?;
    }
    if let Some(hdr10plus) = &c.hdr10plus {
        field(f, "hdr10+", [hdr10plus_line(hdr10plus)])?;
    }
    match &c.generate {
        Some(generate) => field(f, "generate", generate_lines(generate)),
        None => Ok(()),
    }
}

/// How the pass of `c` stores the stream it writes, where that is not a
/// bare HEVC stream. A Matroska copy's entry takes mapping edits, and an
/// av1C edit. The track muxed from an IVF file takes its frames' times from
/// it, and the track's IVF extraction is written out of the copy
fn written_stream_fields(f: &mut fmt::Formatter<'_>, c: &Conversion) -> fmt::Result {
    if c.output.is_none() {
        return Ok(());
    }

    match c.output_format {
        StreamFormat::Raw => match &c.timestamps {
            Some(times) => field(f, "times", [format!("to {}", times.display())]),
            None => Ok(()),
        },
        StreamFormat::Ivf => field(f, "written", ["IVF"]),
        StreamFormat::Mp4 => field(f, "written", ["MP4"]),
        StreamFormat::Matroska => {
            field(f, "written", ["Matroska, the track alone"])?;
            entry_edit_fields(f, &c.mappings, c.av1c_edit())?;
            if let Some(muxed) = &c.muxed_ivf {
                field(f, "times", [format!("of {}", muxed.ivf.display())])?;
            }

            match &c.extraction {
                Some(_) => field(f, "extraction", ["IVF, out of the copy"]),
                None => Ok(()),
            }
        }
    }
}

/// What a Matroska copy writes into a kept track's entry: `mappings`, and
/// the av1C edit `codec_private`
fn entry_edit_fields(
    f: &mut fmt::Formatter<'_>,
    mappings: &MappingEdits,
    codec_private: CodecPrivateEdit,
) -> fmt::Result {
    field(f, "mappings", mapping_lines(mappings))?;
    match codec_private {
        // the one CodecPrivate a plan asks of the caller is the av1C of
        // `Conversion::av1c_edit`
        CodecPrivateEdit::FromCaller => field(f, "av1C", ["without its RPU and HDR10+"]),
        CodecPrivateEdit::Keep => Ok(()),
    }
}

fn bake_fields(f: &mut fmt::Formatter<'_>, node: &Node, bake: &Bake) -> fmt::Result {
    let source =
        (bake.track).map_or_else(|| "first HEVC track".to_owned(), |n| format!("track {n}"));
    field(f, "source", [source])?;
    if bake.format == StreamFormat::Mp4 {
        field(f, "mp4 move", [format!("{} ns", bake.moved_nanos)])?;
    }

    field(f, "encode", node.encode_lines(&bake.encode_args))?;
    if let Some(duration) = bake.frame_duration {
        field(f, "frame", [format!("{duration} ns")])?;
    }

    match &bake.hdr10plus_measurement {
        Some(measured) => field(f, "measured", [picture_line(&measured.picture)]),
        None => Ok(()),
    }
}

/// What the mux reads of a bake, and what it writes into the baked frames
fn baking_fields(f: &mut fmt::Formatter<'_>, baking: &Baking) -> fmt::Result {
    let file = file_prefix(baking.fed_source);
    field(f, "baked", [format!("track {file}{}", baking.fed_number)])?;
    let (kind, times) = match &baking.stream {
        BakedStream::Hevc(stream) => ("HEVC", &stream.times),
        BakedStream::Av1(ivf) => ("IVF", &ivf.times),
    };
    let named = |path: &Path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    let stream = format!("{kind} {}", named(baking.stream.path()));
    let times = times
        .as_deref()
        .map(|times| format!("times {}", named(times)));
    field(f, "stream", [Some(stream), times].into_iter().flatten())?;
    let hdr10 = &baking.static_hdr10;
    let display = (hdr10.min_luminance.zip(hdr10.max_luminance))
        .map(|(min, max)| format!("mastering display {min} to {max} cd/m²"));
    let light = (hdr10.max_cll.zip(hdr10.max_fall))
        .map(|(max_cll, max_fall)| format!("MaxCLL {max_cll}, MaxFALL {max_fall}"));
    field(f, "static", [display, light].into_iter().flatten())?;
    if let Some(patch) = &baking.gpu_stream_patch {
        field(f, "patch", gpu_stream_patch_lines(patch))?;
    }
    if let Some((rate, scale)) = baking.ivf_rate {
        field(f, "ivf rate", [format!("{rate}/{scale}")])?;
    }

    match &baking.carry {
        Some(carry) => {
            carry_fields(f, carry)?;
            field(f, "mappings", carry.mappings.iter().map(added_mapping_line))
        }
        None => Ok(()),
    }
}

fn gpu_stream_pass_fields(f: &mut fmt::Formatter<'_>, pass: &GpuStreamPass) -> fmt::Result {
    field(f, "encode", [format!("track {}", pass.encoded.1)])?;
    if let Some(duration) = pass.frame_duration {
        field(f, "frame", [format!("{duration} ns")])?;
    }

    field(f, "patch", gpu_stream_patch_lines(&pass.patch))
}

/// `patch` as the lines of a field: the mastering display's luminances,
/// the light levels, then the SPS's siting and colour
pub(in crate::ops) fn gpu_stream_patch_lines(patch: &GpuStreamPatch) -> Vec<String> {
    let values = patch.static_hdr10.unwrap_or_default();
    let display = (values.mastering_display).map(|display| {
        let (min, max) = (display.min_luminance, display.max_luminance);
        format!("mastering display {min} to {max} cd/m²")
    });
    let light = (values.light_level)
        .map(|light| format!("MaxCLL {}, MaxFALL {}", light.max_cll, light.max_fall));
    let siting = (patch.sps_colour.and_then(|colour| colour.siting))
        .map(|siting| format!("chroma_sample_loc_type {siting} in the SPS"));
    let unspecified = patch.sps_colour.map(|colour| colour.unspecified);
    let unspecified = unspecified.unwrap_or_default().in_vui_order();
    let names: Vec<&str> = (["primaries", "transfer", "matrix"].into_iter())
        .zip(unspecified)
        .filter(|&(_, unspecified)| unspecified)
        .map(|(name, _)| name)
        .collect();
    let colour =
        (!names.is_empty()).then(|| format!("{} unspecified in the SPS", names.join(", ")));

    [display, light, siting, colour]
        .into_iter()
        .flatten()
        .collect()
}

fn carry_fields(f: &mut fmt::Formatter<'_>, carry: &Carry) -> fmt::Result {
    // the field names an AV1 source's codec alone
    let codec = match carry.source_codec {
        VideoCodec::Hevc => "",
        VideoCodec::Av1 => ", AV1",
    };
    field(f, "source", [format!("track {}{codec}", carry.track)])?;
    if let Some(clock) = &carry.mp4 {
        field(f, "mp4 move", [format!("{} ns", clock.moved_nanos)])?;
        // ffmpeg reads none of a bake's source, so its carry pairs no frame
        // by ffprobe's start of the file
        if !carry.baked {
            let start = clock.ffprobe_start_micros;
            field(f, "ffprobe start", [format!("{start} µs")])?;
        }
    }

    if let Some((_, number)) = &carry.encoded {
        field(f, "encode", [format!("track {number}")])?;
    }

    if carry.extraction.is_some() {
        field(f, "extraction", ["IVF, beside the copy"])?;
    }

    if let Some(patch) = &carry.gpu_stream_patch {
        field(f, "patch", gpu_stream_patch_lines(patch))?;
    }

    if carry.baked {
        field(f, "mapping", ["removed from every RPU"])?;
    }

    let picture = &carry.picture;
    let (source, encoded) = (picture.source, picture.encoded);
    if picture.moves_the_active_area() {
        let [left, right, top, bottom] = picture.cut;
        let lines = [
            format!("{}x{} to {}x{}", source.0, source.1, encoded.0, encoded.1),
            format!("cut left {left}, right {right}, top {top}, bottom {bottom}"),
        ];
        field(f, "picture", lines)?;
    }

    if let Some(duration) = carry.frame_duration {
        field(f, "frame", [format!("{duration} ns")])?;
    }

    if let Some(dolby_vision) = &carry.dolby_vision {
        field(f, "dolby vision", dolby_vision_lines(dolby_vision))?;
    }

    match &carry.hdr10plus {
        Some(hdr10plus) => field(f, "hdr10+", [hdr10plus_line(hdr10plus)]),
        None => Ok(()),
    }
}

/// `drop`, `from other.json`, `measured`
fn hdr10plus_line(hdr10plus: &Hdr10Plus) -> String {
    match hdr10plus {
        Hdr10Plus::Drop => "drop".to_owned(),
        Hdr10Plus::File(path) => format!("from {}", path.display()),
        Hdr10Plus::Measured => "measured".to_owned(),
    }
}

/// `remove dvcC, hvcE`, `add dvvC 01 00 10 35 10`
pub(in crate::ops) fn mapping_lines(mappings: &MappingEdits) -> Vec<String> {
    let mut lines = Vec::new();
    if !mappings.remove.is_empty() {
        let removed: Vec<String> = mappings.remove.iter().map(|t| id_type(*t)).collect();
        lines.push(format!("remove {}", removed.join(", ")));
    }
    lines.extend(mappings.add.iter().map(added_mapping_line));
    if let Some(max) = mappings.max_block_addition_id {
        lines.push(format!("max block addition id {max}"));
    }

    lines
}

/// The tool or the library that does the work of `step`. A frontend names
/// none: this tells a graph's steps apart where two do the same work, as
/// mkvmerge and remuxkit's own muxer both remux
pub(in crate::ops) fn engine(step: &Step) -> &'static str {
    match step {
        Step::Mux(mux) => mux_engine(mux),
        Step::Extract(_) | Step::EditInPlace(_) | Step::PatchGpuStream(_) => "remuxkit",
        Step::ExtractThroughFfmpeg { .. }
        | Step::MeasureHdr10Plus(_)
        | Step::Bake(_)
        | Step::Encode { .. } => "ffmpeg",
        // a copy that converts nothing only encodes
        Step::Rewrite(rewrite) if rewrite.conversions.is_empty() => "ffmpeg",
        // the planner gives the copy no job without an encode
        Step::Rewrite(_) => "dolby_vision, ffmpeg",
        Step::Convert(_) | Step::Carry(_) | Step::Generate { .. } => "dolby_vision",
        Step::Remux { .. } => "mkvmerge",
        #[cfg(test)]
        Step::Script { .. } => "script",
    }
}

/// The engine of `mux`: remuxkit, with dolby_vision where a track's frames
/// are converted or carried, and ffmpeg where a track is encoded. The carry
/// into a bake's stream is dolby_vision's. A bake names no ffmpeg here,
/// since it encodes in a step of its own
fn mux_engine(mux: &Mux) -> &'static str {
    let converts = mux.tracks.iter().any(|track| track.conversion.is_some());
    let carries = mux.encodings().any(|encoding| encoding.carry.is_some())
        || mux.bakings().any(|baking| baking.carry.is_some());
    let encodes = mux.encodings().next().is_some();

    match (converts || carries, encodes) {
        (false, false) => "remuxkit",
        (true, false) => "remuxkit, dolby_vision",
        (false, true) => "remuxkit, ffmpeg",
        (true, true) => "remuxkit, dolby_vision, ffmpeg",
    }
}

/// `extract (ffmpeg)`: the step's title and its engine
pub(in crate::ops) fn step_label(step: &Step) -> String {
    format!("{} ({})", step.info().title, engine(step))
}

/// `A:` for a track of the first extra, and nothing for one of the input
fn file_prefix(source: usize) -> String {
    match source {
        0 => String::new(),
        source => format!("{}:", TrackRef::source_label(source)),
    }
}

/// What a mux writes, a line each: `tracks 1 3~ A:2 2>1 1>baked` by the
/// TrackNumbers in the output's order, with `~` after a track whose UID is
/// drawn, `A:` ahead of a track of the first extra, `2>1` for the first
/// track of the encode of track 2, and `1>baked` for the bake of track 1.
/// Then come `title "Film"`, `no chapters`, `track 3: forced on, sync +250
/// ms, also to "sub.srt"` by the output's order, and `attachments: add
/// "cover.png", keep 2`. A synced track that a reader of its own reads says
/// `read by itself`
pub(in crate::ops) fn mux_lines(mux: &Mux) -> Vec<String> {
    let numbers = mux.tracks.iter().map(|track| {
        let drawn = if track.drawn() { "~" } else { "" };
        match mux.sources.get(track.source) {
            Some(Source::Encoded(encoding)) => {
                let file = file_prefix(encoding.fed_source);
                format!("{file}{}>{}{drawn}", encoding.fed_number, track.number)
            }
            Some(Source::Baked(baking)) => {
                let file = file_prefix(baking.fed_source);
                format!("{file}{}>baked{drawn}", baking.fed_number)
            }
            _ => format!("{}{}{drawn}", file_prefix(track.source), track.number),
        }
    });
    let numbers: Vec<String> = numbers.collect();
    let mut lines = vec![format!("tracks {}", numbers.join(" "))];
    if mux.webm {
        lines.push("as WebM, each track read by itself".to_owned());
    }
    match &mux.title {
        Edit::Set(title) => lines.push(format!("title {title:?}")),
        Edit::Clear => lines.push("title removed".to_owned()),
        Edit::Keep => {}
    }
    if !mux.keep_chapters {
        lines.push("no chapters".to_owned());
    }

    for (source, file) in mux.sources.iter().enumerate() {
        let Source::Remuxed(remuxing) = file else {
            continue;
        };
        let mut line = match source {
            0 => "the input read by ffmpeg".to_owned(),
            source => format!("file {} read by ffmpeg", TrackRef::source_label(source)),
        };
        if remuxing.moved_nanos != 0 {
            line.push_str(&format!(
                ", moved by {} ms",
                remuxing.moved_nanos / 1_000_000
            ));
        }
        for option in &remuxing.input_options {
            line.push_str(&format!(" {option}"));
        }
        for (stream, filter) in &remuxing.filters {
            line.push_str(&format!(", stream {stream} through {filter}"));
        }
        if remuxing.scratch.is_some() {
            line.push_str(", through a scratch file");
        }
        if remuxing.text_copy.is_some() {
            line.push_str(", from a copy of its text");
        }
        lines.push(line);
    }

    for (place, track) in mux.tracks.iter().enumerate() {
        let mut set = entry_lines(&track.entry);
        set.extend(track.sync.map(|sync| match track.alone {
            true => format!("sync {sync}, read by itself"),
            false => format!("sync {sync}"),
        }));
        let file = track.tap.as_ref().and_then(|path| path.file_name());
        set.extend(file.map(|file| format!("also to {:?}", file.to_string_lossy())));
        if !set.is_empty() {
            lines.push(format!("track {}: {}", place + 1, set.join(", ")));
        }
    }

    let added = (mux.attached.iter()).map(|added| format!("add {:?}", added.name));
    let kept = (mux.kept_attachments.iter()).map(|place| format!("keep {place}"));
    let all: Vec<String> = added.chain(kept).collect();
    if !all.is_empty() {
        lines.push(format!("attachments: {}", all.join(", ")));
    }

    lines
}

/// What a Matroska copy sets in Info, in the output's entries and in the
/// attachments, a line each: `title "Film"`, `track 3: forced on, language
/// de-AT (ger)`, `attachments: add "cover.png", keep uid 9`
pub(in crate::ops) fn copy_edit_lines(edits: &CopyEdits) -> Vec<String> {
    let mut lines = Vec::new();
    match &edits.title {
        Edit::Set(title) => lines.push(format!("title {title:?}")),
        Edit::Clear => lines.push("title removed".to_owned()),
        Edit::Keep => {}
    }

    for (place, track) in edits.tracks.iter().enumerate() {
        let entry = match track {
            OutputTrack::Kept(track) => &track.entry,
            OutputTrack::Spliced(track) => &track.entry,
        };
        let set = entry_lines(entry);
        if !set.is_empty() {
            lines.push(format!("track {}: {}", place + 1, set.join(", ")));
        }
    }

    if let Some(attachments) = &edits.attachments {
        let added = (attachments.added.iter()).map(|added| format!("add {:?}", added.name));
        let kept = (attachments.kept.iter()).map(|uid| format!("keep uid {uid}"));
        let all: Vec<String> = added.chain(kept).collect();
        let listed = if all.is_empty() {
            "none".to_owned()
        } else {
            all.join(", ")
        };
        lines.push(format!("attachments: {listed}"));
    }

    lines
}

/// What an edit in place sets: the title, each track's entry by its
/// TrackNumber, the attachments and the chapters
pub(in crate::ops) fn in_place_edit_lines(edits: &InPlaceEdits) -> Vec<String> {
    let mut lines = Vec::new();
    match &edits.title {
        Edit::Set(title) => lines.push(format!("title {title:?}")),
        Edit::Clear => lines.push("title removed".to_owned()),
        Edit::Keep => {}
    }

    for track in &edits.tracks {
        let number = track
            .number
            .map_or_else(|| "?".to_owned(), |n| n.to_string());
        let set = entry_lines(&track.entry).join(", ");
        lines.push(format!("entry {number}: {set}"));
    }

    if let Some(attachments) = &edits.attachments {
        let added = (attachments.added.iter()).map(|added| format!("add {:?}", added.name));
        let deleted =
            (attachments.deleted.iter()).map(|deleted| format!("delete {}", deleted.place));
        let all: Vec<String> = deleted.chain(added).collect();
        lines.push(format!("attachments: {}", all.join(", ")));
    }
    if edits.drop_chapters {
        lines.push("no chapters".to_owned());
    }

    lines
}

/// What `entry` sets: each flag, the name and the language
fn entry_lines(entry: &EntryEdits) -> Vec<String> {
    let mut set: Vec<String> = (entry.flags.iter())
        .map(|(flag, on)| {
            let flag = TrackFlag::from(*flag);
            format!("{flag} {}", if *on { "on" } else { "off" })
        })
        .collect();
    match &entry.name {
        Edit::Set(name) => set.push(format!("name {name:?}")),
        Edit::Clear => set.push("name removed".to_owned()),
        Edit::Keep => {}
    }
    if let Some(language) = &entry.language {
        set.push(format!(
            "language {} ({})",
            language.bcp47, language.iso_639_2
        ));
    }

    set
}

/// `add dvvC 01 00 10 35 10`
fn added_mapping_line(mapping: &BlockAdditionMapping) -> String {
    let data = &mapping.extra_data;
    let end = data.iter().rposition(|b| *b != 0).map_or(0, |at| at + 1);
    let bytes: Vec<String> = data[..end].iter().map(|b| format!("{b:02X}")).collect();

    format!("add {} {}", id_type(mapping.id_type), bytes.join(" "))
}

/// A BlockAddIDType as its four characters where it has them
fn id_type(id_type: u64) -> String {
    let bytes = u32::try_from(id_type).unwrap_or_default().to_be_bytes();
    match bytes.iter().all(u8::is_ascii_alphanumeric) {
        true => String::from_utf8_lossy(&bytes).into_owned(),
        false => id_type.to_string(),
    }
}

/// Writes `label` with the first value on a new indented line. Each value
/// after the first goes on a line of its own, lined up under the first
fn field<T: fmt::Display>(
    f: &mut fmt::Formatter<'_>,
    label: &str,
    values: impl IntoIterator<Item = T>,
) -> fmt::Result {
    for (i, value) in values.into_iter().enumerate() {
        let label = if i == 0 { label } else { "" };
        write!(f, "\n    {label:<14}{value}")?;
    }

    Ok(())
}

fn dolby_vision_lines(dolby_vision: &DolbyVision) -> Vec<String> {
    let source = match &dolby_vision.source {
        RpuSource::Track => "track".to_owned(),
        RpuSource::File(path) => format!("file {}", path.display()),
        RpuSource::Hdr10Plus { peak, file } => match file {
            Some(path) => format!("hdr10+ from {}, peak {peak:?}", path.display()),
            None => format!("hdr10+, peak {peak:?}"),
        },
        RpuSource::MeasuredHdr10Plus { peak } => format!("measured hdr10+, peak {peak:?}"),
    };

    let mut lines = vec![
        format!("source {source}"),
        format!("target {:?}", dolby_vision.target),
    ];
    lines.extend(
        dolby_vision
            .active_area
            .as_ref()
            .map(|area| format!("active area {area:?}")),
    );
    lines.extend(dolby_vision.level6.as_ref().map(level6_line));
    lines.extend(
        dolby_vision
            .cm_version
            .map(|version| format!("cm version {version:?}")),
    );
    lines
}

fn measurement_fields(f: &mut fmt::Formatter<'_>, measurement: &Measurement) -> fmt::Result {
    let track = (measurement.track)
        .map(|number| format!(", track {number}"))
        .unwrap_or_default();
    // the field names an AV1 track's codec alone
    let codec = match measurement.codec {
        VideoCodec::Hevc => "",
        VideoCodec::Av1 => ", AV1",
    };
    let stream = format!("{:?}{track}{codec}", measurement.format);
    field(f, "stream", [stream])?;
    field(f, "filters", &measurement.filters)?;
    field(f, "picture", [picture_line(&measurement.picture)])
}

/// `limited range, chroma TopLeft`
fn picture_line(picture: &MeasuredPicture) -> String {
    let range = if picture.full_range {
        "full"
    } else {
        "limited"
    };

    format!("{range} range, chroma {:?}", picture.siting)
}

fn generate_lines(generate: &Generate) -> [String; 4] {
    let peak = match generate.peak {
        ShotPeakSource::Hdr10Plus(source) => format!("peak {source:?}"),
        ShotPeakSource::BrightestBlock => "peak BrightestBlock".to_owned(),
    };
    let average = if generate.measured_level1.is_some() {
        "average measured"
    } else {
        "average AverageMaxRGB"
    };
    [
        peak,
        average.to_owned(),
        level6_line(&generate.level6),
        format!("cm version {:?}", generate.cm_version),
    ]
}

fn level6_line(level6: &Level6) -> String {
    format!(
        "level6 MaxDML {}, MinDML {}, MaxCLL {}, MaxFALL {}",
        level6.max_display_mastering_luminance,
        level6.min_display_mastering_luminance,
        level6.max_content_light_level,
        level6.max_frame_average_light_level
    )
}

impl Graph {
    /// Debug only Graphviz of the steps alone. A step shows its index and
    /// title. The index is the `k` of its scratch names and of its block
    /// in the graph's text. An edge carries its file's name
    pub(crate) fn dot(&self) -> String {
        let named = self.inner.map(
            |ix, node| format!("#{} {}", ix.index(), node.step.info().title),
            |_, path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            },
        );

        Dot::new(&named).to_string()
    }
}

/// Each step's index and node, in the order they were added
impl fmt::Display for Graph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for ix in self.inner.node_indices() {
            writeln!(f, "#{} {}\n", ix.index(), self.inner[ix])?;
        }

        Ok(())
    }
}
