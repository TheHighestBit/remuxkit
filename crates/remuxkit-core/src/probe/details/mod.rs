use super::convert::is_dropped_statistics_tag;
use super::display::{format_atmos_mix, format_bitrate, format_duration, format_size};
use super::{
    AudioTrack, ContainerInfo, Mp4Answer, Mp4Facts, SpatialAudio, SubtitleKind, SubtitleTrack,
    Track, TrackCommon, TrackEncoding,
};
use super::{FfprobeValue, member};
use crate::extract::route;
use crate::spec::TrackFlag;

mod compared;
mod ffprobe;
mod video;

use ffprobe::ffprobe_section;
use video::video_sections;

/// Everything the probe knows of one track, in headed sections
#[derive(Debug, Clone, PartialEq)]
pub struct TrackDetails {
    pub sections: Vec<Section>,
}

/// A heading over what the probe knows of one part of a track
#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    /// In upper case, such as `PICTURE`
    pub title: &'static str,
    pub body: SectionBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SectionBody {
    /// One value to a name
    Fields(Vec<Field>),
    /// One value from each of `sources` to a name, side by side
    Compared {
        sources: &'static [&'static str],
        rows: Vec<ComparedRow>,
    },
    /// Sentences, such as the warnings of a track
    Notes(Vec<String>),
}

/// A named value. A field in a group stands one deeper than the group
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    /// How many groups the field stands in
    pub depth: usize,
    pub name: String,
    pub value: FieldValue,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    Text(String),
    /// The probe does not know the value
    Unknown,
    /// The name heads the fields one deeper that follow it
    Group,
}

/// A name with a value from each source of its section
#[derive(Debug, Clone, PartialEq)]
pub struct ComparedRow {
    pub name: &'static str,
    /// The value of each source in the section's order. `None` where the
    /// source gives none
    pub values: Vec<Option<String>>,
    /// Two sources give values that disagree. A value that says it is
    /// unspecified disagrees with none
    pub differs: bool,
}

/// What a line of the text form holds
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A section's title
    Heading,
    Field,
    /// A compared row whose sources disagree
    Differs,
    Note,
}

impl TrackDetails {
    /// What the probe knows of `track`, a track of a file in `container`
    pub fn of(track: &Track, container: &ContainerInfo) -> TrackDetails {
        let sections = match track {
            Track::Video(video) => video_sections(video, container),
            Track::Audio(audio) => audio_sections(audio),
            Track::Subtitle(subtitle) => subtitle_sections(subtitle),
            Track::Other { index, codec_type } => {
                let mut fields = Fields::default();
                fields.text("index", index.to_string());
                fields.text("kind", codec_type.as_str());
                vec![fields.section("TRACK")]
            }
        };

        TrackDetails { sections }
    }

    /// The details as lines of text, each with what it holds. Each
    /// section's values line up past its widest name. A blank line stands
    /// between sections
    pub fn text_lines(&self) -> Vec<(LineKind, String)> {
        let mut lines = Vec::new();
        for (at, section) in self.sections.iter().enumerate() {
            if at > 0 {
                lines.push((LineKind::Field, String::new()));
            }

            section_lines(section, &mut lines);
        }

        lines
    }
}

/// The text form, as `text_lines` gives it
impl std::fmt::Display for TrackDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (_, line) in self.text_lines() {
            writeln!(f, "{line}")?;
        }

        Ok(())
    }
}

/// How far a field's name stands in from the section's title
const INDENT: usize = 2;

/// How far a group's fields stand in from the group's name
const GROUP_INDENT: usize = 2;

/// Between a name and its value, and between two compared values
const GAP: usize = 2;

/// Adds the lines of `section` to `lines`
fn section_lines(section: &Section, lines: &mut Vec<(LineKind, String)>) {
    let width = |text: &str| text.chars().count();
    let pad =
        |text: &str, to: usize| format!("{text}{}", " ".repeat(to.saturating_sub(width(text))));
    match &section.body {
        SectionBody::Fields(fields) => {
            let indent = |depth: usize| INDENT + GROUP_INDENT * depth;
            let names = (fields.iter())
                .filter(|field| field.value != FieldValue::Group)
                .map(|field| indent(field.depth) + width(&field.name));
            let column = names.max().unwrap_or(0) + GAP;

            lines.push((LineKind::Heading, section.title.to_owned()));
            for field in fields {
                let name = format!("{}{}", " ".repeat(indent(field.depth)), field.name);
                let line = match &field.value {
                    FieldValue::Text(value) => format!("{}{value}", pad(&name, column)),
                    FieldValue::Unknown => format!("{}—", pad(&name, column)),
                    FieldValue::Group => name,
                };
                lines.push((LineKind::Field, line));
            }
        }
        SectionBody::Compared { sources, rows } => {
            let column = rows.iter().map(|row| width(row.name)).max().unwrap_or(0) + INDENT + GAP;
            let value_widths: Vec<usize> = (sources.iter().enumerate())
                .map(|(at, source)| {
                    let values = rows
                        .iter()
                        .map(|row| row.values[at].as_deref().map_or(1, width));
                    values.fold(width(source), usize::max) + GAP
                })
                .collect();
            let row_text = |name: &str, values: Vec<&str>| {
                let mut line = pad(name, column);
                for (at, value) in values.iter().enumerate() {
                    match at + 1 == values.len() {
                        true => line.push_str(value),
                        false => line.push_str(&pad(value, value_widths[at])),
                    }
                }
                line
            };

            lines.push((LineKind::Heading, row_text(section.title, sources.to_vec())));
            for row in rows {
                let values = row
                    .values
                    .iter()
                    .map(|v| v.as_deref().unwrap_or("—"))
                    .collect();
                let name = format!("{}{}", " ".repeat(INDENT), row.name);
                let line = row_text(&name, values);
                lines.push(match row.differs {
                    true => (LineKind::Differs, format!("{line}  differs")),
                    false => (LineKind::Field, line),
                });
            }
        }
        SectionBody::Notes(notes) => {
            lines.push((LineKind::Heading, section.title.to_owned()));
            for note in notes {
                lines.push((LineKind::Note, format!("{}{note}", " ".repeat(INDENT))));
            }
        }
    }
}

/// The fields of a section as they are added, each at the depth of the
/// groups open at the time
#[derive(Default)]
struct Fields {
    fields: Vec<Field>,
    depth: usize,
}

impl Fields {
    fn push(&mut self, name: impl Into<String>, value: FieldValue) {
        self.fields.push(Field {
            depth: self.depth,
            name: name.into(),
            value,
        });
    }

    fn text(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.push(name, FieldValue::Text(value.into()));
    }

    /// `value`, or an unknown value for `None`
    fn maybe(&mut self, name: impl Into<String>, value: Option<impl Into<String>>) {
        match value {
            Some(value) => self.text(name, value),
            None => self.push(name, FieldValue::Unknown),
        }
    }

    fn yes_no(&mut self, name: impl Into<String>, value: bool) {
        self.text(name, if value { "yes" } else { "no" });
    }

    /// Heads a group. The fields added until `close` stand in it
    fn open(&mut self, name: impl Into<String>) {
        self.push(name, FieldValue::Group);
        self.depth += 1;
    }

    fn close(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn section(self, title: &'static str) -> Section {
        Section {
            title,
            body: SectionBody::Fields(self.fields),
        }
    }
}

fn audio_sections(audio: &AudioTrack) -> Vec<Section> {
    let AudioTrack {
        common,
        channels,
        channel_layout,
        sample_rate,
        bit_depth,
        profile,
        spatial,
        extended_surround,
        dialnorm,
        first_frame: _,
        starts_with_a_frame: _,
        bytes_ahead_of_a_frame: _,
    } = audio;

    let mut fields = Fields::default();
    fields.maybe("channels", channels.map(|n| n.to_string()));
    fields.maybe("channel layout", channel_layout.as_deref());
    fields.maybe("sample rate", sample_rate.map(|hz| format!("{hz} Hz")));
    fields.maybe("bit depth", bit_depth.map(|depth| depth.to_string()));
    fields.maybe("profile", profile.as_deref());
    fields.yes_no("lossless", audio.is_lossless());
    let spatial = match spatial {
        SpatialAudio::None => "none".to_owned(),
        SpatialAudio::DtsX => "DTS:X".to_owned(),
        SpatialAudio::Atmos { objects, bed } => match format_atmos_mix(*objects, bed.as_deref()) {
            Some(mix) => format!("Atmos ({mix})"),
            None => "Atmos".to_owned(),
        },
    };
    fields.text("spatial audio", spatial);
    fields.text(
        "extended surround",
        extended_surround.map_or("none".to_owned(), |extended| extended.to_string()),
    );
    fields.maybe("dialnorm", dialnorm.map(|db| format!("{db} dB")));

    let mut sections = vec![common_section(common)];
    sections.extend(mp4_section(common));
    sections.push(fields.section("AUDIO"));
    sections.extend(ffprobe_section("FFPROBE STREAM", common.ffprobe.as_deref()));
    sections
}

fn subtitle_sections(subtitle: &SubtitleTrack) -> Vec<Section> {
    let SubtitleTrack { common, kind } = subtitle;

    let mut fields = Fields::default();
    fields.text(
        "kind",
        match kind {
            SubtitleKind::Text => "text",
            SubtitleKind::Bitmap => "bitmap",
            SubtitleKind::Unknown => "unknown",
        },
    );

    let mut sections = vec![common_section(common)];
    sections.extend(mp4_section(common));
    sections.push(fields.section("SUBTITLE"));
    sections.extend(ffprobe_section("FFPROBE STREAM", common.ffprobe.as_deref()));
    sections
}

/// The section of what every kind of track has
fn common_section(common: &TrackCommon) -> Section {
    let TrackCommon {
        index,
        codec,
        codec_id,
        language,
        language_ietf,
        title,
        // the flags line names each of these through `TrackFlag`
        default: _,
        forced: _,
        hearing_impaired: _,
        visual_impaired: _,
        commentary: _,
        original: _,
        text_descriptions: _,
        start_secs,
        duration_secs,
        bit_rate,
        size_bytes,
        frames,
        uid,
        number,
        // the refusal of a remux of the track names it
        unnumbered: _,
        content_encoding_algorithms,
        content_encodings,
        block_additions,
        // the section of ffprobe's stream lists it
        ffprobe: _,
        // a section of its own lists it
        mp4,
        // the same section lists it
        fragmented: _,
    } = common;

    let mut fields = Fields::default();
    fields.text("index", index.to_string());
    fields.text("codec", codec.as_str());
    fields.maybe("codec id", codec_id.as_deref());
    fields.maybe("title", title.as_deref());
    fields.maybe("language", language.as_deref());
    fields.maybe("language (BCP 47)", language_ietf.as_deref());
    let flags: Vec<String> = (TrackFlag::ALL.into_iter())
        .filter(|flag| flag.of(common))
        .map(|flag| flag.to_string())
        .collect();
    fields.text(
        "flags",
        match flags.is_empty() {
            true => "none".to_owned(),
            false => flags.join(", "),
        },
    );
    fields.maybe("start", start_secs.map(|secs| format!("{secs:.3} s")));
    fields.maybe(
        "duration",
        duration_secs.map(|secs| format!("{} ({secs:.3} s)", format_duration(secs))),
    );
    fields.maybe(
        "bit rate",
        bit_rate.map(|bps| format!("{} ({bps} b/s)", format_bitrate(bps))),
    );
    fields.maybe(
        "size",
        size_bytes.map(|bytes| format!("{} ({bytes} bytes)", format_size(bytes))),
    );
    fields.maybe("frames", frames.map(|n| n.to_string()));
    fields.text("statistics tags", statistics_text(common));
    let number_name = match mp4 {
        Some(_) => "MP4 track ID",
        None => "Matroska number",
    };
    fields.maybe(number_name, number.map(|n| n.to_string()));
    fields.maybe("Matroska UID", uid.map(|uid| uid.to_string()));
    fields.text("content encodings", encodings_text(content_encodings));
    fields.maybe(
        "content encoding algorithms",
        content_encoding_algorithms.as_deref(),
    );
    fields.yes_no("block additions", *block_additions);

    fields.section("TRACK")
}

/// What remuxkit's own reader of an MP4 file says of `common`, a track:
/// where its edit starts it, and whether it serves each feature, or why
/// not. The extraction of a track whose CodecID has no output format is
/// refused in the words of the extraction's refusal. The remux of a track
/// of a fragmented file is answered as the muxer reads the file. `None`
/// for a track the reader says nothing of
fn mp4_section(common: &TrackCommon) -> Option<Section> {
    let facts = common.reader_facts_as_planned()?;
    // an untimed track has no start, and its extraction says why. The
    // remux says what a track it does not carry is
    let Mp4Facts {
        start_nanos,
        first_block_nanos,
        end_nanos,
        timed: _,
        extraction,
        pass,
        carry,
        bake,
        table_mismatch,
        uncarried: _,
        enabled,
        language_stated: _,
    } = &facts;
    let answer_text = |served: &Mp4Answer| match served {
        Mp4Answer::Served => "yes".to_owned(),
        Mp4Answer::Refused(refusal) => format!("no: {refusal}"),
    };

    let mut fields = Fields::default();
    fields.maybe(
        "start after the edit",
        start_nanos.map(seconds_to_the_nanosecond),
    );
    fields.maybe(
        "first block after the edit",
        first_block_nanos.map(seconds_to_the_nanosecond),
    );
    fields.maybe(
        "end after the edit",
        end_nanos.map(seconds_to_the_nanosecond),
    );
    let tables = table_mismatch.map(|counts| counts.to_string());
    fields.text(
        "sample tables",
        tables.unwrap_or_else(|| "agree".to_owned()),
    );
    if !enabled {
        fields.text("enabled", "no");
    }
    let no_format = (common.codec_id.as_deref()).filter(|codec_id| route(codec_id).is_none());
    let extraction = match (extraction, no_format) {
        (Mp4Answer::Served, Some(codec_id)) => {
            format!("no: remuxkit has no output format for {codec_id}")
        }
        (answer, _) => answer_text(answer),
    };
    fields.text("remux", remux_text(common.reader_facts()?));
    fields.text("extraction", extraction);
    fields.text("pass and measure", answer_text(pass));
    fields.text("carry", answer_text(carry));
    fields.text("bake", answer_text(bake));

    Some(fields.section("MP4 READER"))
}

/// What a remux into a new Matroska file does with a track of which
/// remuxkit's MP4 reader says `facts`, where the job keeps the track as its
/// file has it
fn remux_text(facts: Mp4Facts) -> String {
    if let Some(left_out) = facts.left_out_of_a_remux() {
        return format!("left out: it {left_out}");
    }

    match facts.remux_refusal() {
        Some(refusal) => format!("no: {refusal}"),
        None => "yes".to_owned(),
    }
}

/// `nanos` in seconds, to the nanosecond: `-0.021333333 s`
fn seconds_to_the_nanosecond(nanos: i64) -> String {
    let sign = if nanos < 0 { "-" } else { "" };
    let magnitude = nanos.unsigned_abs();
    let (whole, fraction) = (magnitude / 1_000_000_000, magnitude % 1_000_000_000);

    format!("{sign}{whole}.{fraction:09} s")
}

/// What became of the statistics tags of the track: the bit rate, the byte
/// count and the frame count. The probe leaves out tags counted from a
/// longer file. ffprobe's stream still shows them
fn statistics_text(common: &TrackCommon) -> &'static str {
    let tags = common
        .ffprobe
        .as_deref()
        .and_then(|stream| member(stream, "tags"));
    let tagged = match tags {
        Some(FfprobeValue::Object(tags)) => {
            (tags.iter()).any(|(key, _)| is_dropped_statistics_tag(key))
        }
        _ => false,
    };
    let used = common.bit_rate.is_some() || common.size_bytes.is_some() || common.frames.is_some();

    match (tagged, used) {
        (false, _) => "none",
        (true, true) => "used",
        (true, false) => "left out: counted from a longer file",
    }
}

/// The ContentEncodings of a Matroska entry, in their order
fn encodings_text(encodings: &[TrackEncoding]) -> String {
    if encodings.is_empty() {
        return "none".to_owned();
    }

    let names =
        encodings.iter().map(
            |&TrackEncoding { kind, algorithm }| match (kind, algorithm) {
                (0, 0) => "zlib compression".to_owned(),
                (0, 3) => "header stripping".to_owned(),
                (0, other) => format!("compression {other}"),
                (1, _) => "encryption".to_owned(),
                (other, _) => format!("encoding of type {other}"),
            },
        );

    names.collect::<Vec<_>>().join(", ")
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
