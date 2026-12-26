mod commands;
mod progress;
mod theme;

use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::LazyLock;

use clap::Parser;
use remuxkit_core::encoder_parameters::SavedSets;
use remuxkit_core::probe::TrackKind;
use remuxkit_core::spec::{
    AudioCodec, AudioEncode, Downmix, DvTarget, Encode, EncoderParameters, EncoderSettings,
    ExtractRef, FelUse, Level6, NvencPreset, PeakSource, PictureCrop, Preset, Rational,
    SVT_AV1_PARALLELISM, ScaleToFit, TrackFlag, TrackRef, TrackSync, VideoCodec, VideoEncode,
    VideoEncoder, X265Preset,
};
use remuxkit_core::tools::{DecodeOn, Tools, platform_encoders};
use remuxkit_ffmpeg::LICENCE_LINES;

/// What `--version` prints after the program's name. The GNU Coding
/// Standards ask for the copyright and licence lines after the version.
/// `-V` prints the version alone
static LONG_VERSION: LazyLock<String> = LazyLock::new(|| {
    let version = env!("CARGO_PKG_VERSION");
    let licences = "`remuxkit-cli licences` prints the notices of what remuxkit's binaries link \
                    and embed.";
    format!("{version}\n{LICENCE_LINES}\n{licences}")
});

#[derive(Parser)]
#[allow(clippy::large_enum_variant)]
#[command(
    version,
    long_version = LONG_VERSION.as_str(),
    about = "Inspect, remux, extract and encode video files",
    after_help = "Start with `remuxkit-cli probe FILE`. The other commands take the track ids it lists."
)]
enum Cli {
    /// Show a file's tracks, chapters and attachments
    Probe {
        /// The file to inspect
        path: PathBuf,

        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto)]
        color: ColorMode,

        /// Print the result as JSON
        #[arg(long)]
        json: bool,

        /// Also print every detail of each track
        #[arg(long, conflicts_with = "json")]
        details: bool,
    },

    /// Write a new MKV from other files, or edit one in place
    #[command(
        after_help = REMUX_HELP,
        group(clap::ArgGroup::new("destination").args(["output", "in_place"]).required(true))
    )]
    Remux {
        /// The file to remux: a video file or a bare stream
        path: PathBuf,

        /// The MKV to write
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,

        /// Boxed to keep the subcommand enum small
        #[command(flatten)]
        opts: Box<RemuxOpts>,

        #[command(flatten)]
        tools: ToolArgs,

        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// Write tracks, attachments or chapters to files of their own
    #[command(after_help = EXTRACT_HELP)]
    Extract {
        /// The MKV or MP4 to read, or a bare HEVC or IVF stream for its HDR metadata
        path: PathBuf,

        #[command(flatten)]
        opts: ExtractOpts,

        #[command(flatten)]
        tools: ToolArgs,

        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List the GPUs and encoders this machine can use
    Devices {
        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List the parameters `--encoder-params` takes
    #[command(after_help = PARAMETERS_HELP)]
    Parameters {
        /// hevc or av1
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// Only list parameters that mention this text
        text: Option<String>,

        /// cpu, nvenc, amf, vulkan, vaapi, qsv or videotoolbox
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,

        /// Print the result as JSON
        #[arg(long)]
        json: bool,

        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List, save or remove named sets of encoder parameters
    #[command(after_help = ENCODER_SETS_HELP)]
    EncoderSets {
        #[command(subcommand)]
        action: Option<SetsAction>,

        /// Use color: auto, always or never
        #[arg(long, value_enum, hide_possible_values = true, default_value_t = ColorMode::Auto, global = true)]
        color: ColorMode,
    },

    /// Print the licences of remuxkit and what it includes
    Licences,
}

#[derive(clap::Subcommand)]
enum SetsAction {
    /// Save a set
    Save {
        /// A name for the set
        name: String,

        /// hevc or av1
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// The parameters in quotes, as `--encoder-params` takes them
        #[arg(allow_hyphen_values = true)]
        line: String,

        /// cpu, nvenc, amf, vulkan, vaapi, qsv or videotoolbox
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,

        /// Replace the set if it exists
        #[arg(long)]
        replace: bool,
    },

    /// Remove a set
    Remove {
        /// The set's name
        name: String,

        /// hevc or av1
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// The set's encoder
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,
    },
}

/// What decodes a video track, and the GPU each GPU encoder runs on
#[derive(clap::Args)]
// ends the heading of the CLI options before these
#[command(next_help_heading = None::<&'static str>)]
struct ToolArgs {
    /// Decode on cpu, or on a GPU by part of its name; see `devices`
    #[arg(long, value_name = "cpu|NAME", value_parser = parse_decode_on)]
    decode_on: Option<DecodeOn>,

    /// Encode on a GPU by part of its name, e.g. nvenc:3090
    #[arg(long, value_name = "ENCODER:NAME", value_parser = parse_encode_gpu)]
    encode_gpu: Vec<(VideoEncoder, String)>,
}

impl ToolArgs {
    fn resolve(self) -> Tools {
        let mut tools = Tools::default();
        if let Some(decode_on) = self.decode_on {
            tools.decode_on = decode_on;
        }

        // a later `--encode-gpu` of an encoder replaces an earlier one
        tools.encode_gpus.extend(self.encode_gpu);

        tools
    }
}

/// `tools`, once each one starts. A spinner shows while they are checked,
/// since the check starts the tools in turn, and lists the GPUs when one
/// is named
async fn verified(tools: Tools) -> anyhow::Result<Tools> {
    let checking = progress::spinner("Checking the tools…");
    tools.verify().await?;
    checking.finish_and_clear();

    Ok(tools)
}

// The headings `remux --help` groups its CLI options under
const TRACKS: &str = "Tracks";
const TRACK_FLAGS: &str = "Track flags";
const CONTAINER: &str = "Title, chapters and attachments";
const EXTRACTION: &str = "Also write to separate files";

const SYNC_HELP: &str = "\
Shift audio or subtitles by milliseconds, e.g. 3:-500;
a STRETCH of 25/23.976 fits 25 fps subtitles to 23.976 fps video";

/// The remux edits, mapped onto a `RemuxSpec` by the remux command
#[derive(clap::Args)]
struct RemuxOpts {
    /// Edit the input itself: metadata, chapters and attachments only
    #[arg(long)]
    in_place: bool,

    /// Replace files that already exist
    #[arg(long)]
    overwrite: bool,

    /// Print the plan without running it
    #[arg(long)]
    dry_run: bool,

    /// Tracks to keep, in output order (default: all)
    #[arg(long, value_delimiter = ',', value_name = "IDS", help_heading = TRACKS)]
    keep: Option<Vec<TrackRef>>,

    /// Add the tracks of another file (repeatable)
    #[arg(long, value_name = "FILE", conflicts_with = "in_place", help_heading = TRACKS)]
    add: Vec<PathBuf>,

    /// Set the language, e.g. 1:en
    #[arg(
        long = "language",
        value_parser = parse_ref_value,
        value_name = "ID:LANG",
        help_heading = TRACKS
    )]
    languages: Vec<(TrackRef, String)>,

    /// Set the name, e.g. 1:Commentary; an empty one removes it
    #[arg(
        long = "name",
        value_parser = parse_ref_value,
        value_name = "ID:NAME",
        help_heading = TRACKS
    )]
    names: Vec<(TrackRef, String)>,

    #[arg(
        long = "sync",
        value_parser = parse_sync,
        value_name = "ID:SHIFT[,STRETCH]",
        conflicts_with = "in_place",
        help_heading = TRACKS,
        help = SYNC_HELP
    )]
    sync: Vec<(TrackRef, TrackSync)>,

    /// Make a track the default, clearing the others of its kind
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    default: Vec<TrackRef>,

    /// Clear the default flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_default: Vec<TrackRef>,

    /// Set the forced flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    forced: Vec<TrackRef>,

    /// Clear the forced flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_forced: Vec<TrackRef>,

    /// Set the SDH flag
    #[arg(
        long,
        visible_alias = "hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    sdh: Vec<TrackRef>,

    /// Clear the SDH flag
    #[arg(
        long,
        visible_alias = "no-hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_sdh: Vec<TrackRef>,

    /// Set the visual impaired flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    visual_impaired: Vec<TrackRef>,

    /// Clear the visual impaired flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_visual_impaired: Vec<TrackRef>,

    /// Set the commentary flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    commentary: Vec<TrackRef>,

    /// Clear the commentary flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_commentary: Vec<TrackRef>,

    /// Set the original language flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    original: Vec<TrackRef>,

    /// Clear the original language flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_original: Vec<TrackRef>,

    /// Set the text descriptions flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    text_descriptions: Vec<TrackRef>,

    /// Clear the text descriptions flag
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "IDS",
        help_heading = TRACK_FLAGS
    )]
    no_text_descriptions: Vec<TrackRef>,

    /// Set the file's title; an empty one removes it
    #[arg(long, help_heading = CONTAINER)]
    title: Option<String>,

    /// Replace the chapters with those of an XML or text file
    #[arg(long, value_name = "FILE", help_heading = CONTAINER)]
    chapters: Option<PathBuf>,

    /// Replace the chapters with one every so many minutes
    #[arg(
        long,
        value_name = "MINUTES",
        conflicts_with_all = ["no_chapters", "chapters"],
        help_heading = CONTAINER
    )]
    generate_chapters: Option<NonZeroU32>,

    /// Rename the chapters: numbered (Chapter 01, 02, …) or none
    #[arg(
        long,
        value_enum,
        hide_possible_values = true,
        value_name = "NAMES",
        conflicts_with_all = ["no_chapters", "chapters"],
        help_heading = CONTAINER
    )]
    chapter_names: Option<NewChapterNames>,

    /// Drop the chapters
    #[arg(long, conflicts_with = "chapters", help_heading = CONTAINER)]
    no_chapters: bool,

    /// Attach a file, such as a font (repeatable)
    #[arg(long, value_name = "FILE", help_heading = CONTAINER)]
    attach: Vec<PathBuf>,

    /// Attach a JPEG or PNG as cover art (repeatable)
    #[arg(long, value_name = "FILE", help_heading = CONTAINER)]
    cover: Vec<PathBuf>,

    /// Drop attachments by the ids `probe` lists
    #[arg(
        long = "drop-attachment",
        value_delimiter = ',',
        value_name = "IDS",
        value_parser = parse_attachment_id,
        help_heading = CONTAINER
    )]
    drop_attachments: Vec<u64>,

    /// Drop all attachments
    #[arg(long, help_heading = CONTAINER)]
    no_attachments: bool,

    #[command(flatten)]
    encode: EncodeOpts,

    #[command(flatten)]
    dolby_vision: DolbyVisionOpts,

    /// Write a track
    #[arg(
        long = "extract",
        value_parser = parse_extract_item,
        value_name = "ID[:PATH]",
        help_heading = EXTRACTION
    )]
    extract: Vec<ExtractItem>,

    /// Write an attachment
    #[arg(
        long = "extract-attachment",
        value_parser = parse_attachment_item,
        value_name = "ID[:PATH]",
        help_heading = EXTRACTION
    )]
    extract_attachments: Vec<ExtractItem>,

    /// Write a track's Dolby Vision RPUs
    #[arg(
        long = "extract-rpu",
        value_parser = parse_rpu_item,
        value_name = "ID[:PATH]",
        help_heading = EXTRACTION
    )]
    extract_rpus: Vec<ExtractItem>,

    /// Write a track's HDR10+ metadata as JSON
    #[arg(
        long = "extract-hdr10plus",
        value_parser = parse_hdr10plus_item,
        value_name = "ID[:PATH]",
        help_heading = EXTRACTION
    )]
    extract_hdr10plus: Vec<ExtractItem>,

    /// Write the chapters, as text if PATH does not end in .xml
    #[arg(
        long = "extract-chapters",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true,
        help_heading = EXTRACTION
    )]
    extract_chapters: Option<Option<PathBuf>>,

    /// The folder for files without a PATH (default: the input's)
    #[arg(long, value_name = "DIR", help_heading = EXTRACTION)]
    extract_dir: Option<PathBuf>,
}

impl RemuxOpts {
    /// Each track flag, with the ids its setting CLI option names and the
    /// ids its clearing CLI option names
    fn flag_lists(&self) -> [(TrackFlag, &[TrackRef], &[TrackRef]); 7] {
        [
            (TrackFlag::Default, &self.default, &self.no_default),
            (TrackFlag::Forced, &self.forced, &self.no_forced),
            (TrackFlag::HearingImpaired, &self.sdh, &self.no_sdh),
            (
                TrackFlag::VisualImpaired,
                &self.visual_impaired,
                &self.no_visual_impaired,
            ),
            (TrackFlag::Commentary, &self.commentary, &self.no_commentary),
            (TrackFlag::Original, &self.original, &self.no_original),
            (
                TrackFlag::TextDescriptions,
                &self.text_descriptions,
                &self.no_text_descriptions,
            ),
        ]
    }

    /// Every track that a CLI option other than `--encode` names, with
    /// the CLI option
    fn named_tracks(&self) -> Vec<(&'static str, TrackRef)> {
        let keep = ("--keep", self.keep.as_deref().unwrap_or_default());
        let flags = self
            .flag_lists()
            .into_iter()
            .flat_map(|(flag, set, cleared)| {
                [
                    (flag_option(flag, true), set),
                    (flag_option(flag, false), cleared),
                ]
            });
        let listed = std::iter::once(keep)
            .chain(flags)
            .flat_map(|(cli_option, tracks)| tracks.iter().map(move |t| (cli_option, *t)));
        let languages = self.languages.iter().map(|(t, _)| ("--language", *t));
        let names = self.names.iter().map(|(t, _)| ("--name", *t));
        let downmixes = self.encode.downmix.iter().map(|(t, _)| ("--downmix", *t));
        let crops = self.encode.crop.iter().map(|(t, _)| ("--crop", *t));
        let scales = self.encode.scale.iter().map(|(t, _)| ("--scale", *t));
        let fel_uses = self.encode.fel.iter().map(|(t, _)| ("--fel", *t));
        let encoders = self.encode.encoder.iter().map(|(t, _)| ("--encoder", *t));
        let levels = self
            .encode
            .parallelism
            .iter()
            .map(|(t, _)| ("--parallelism", *t));
        let lines = self
            .encode
            .encoder_params
            .iter()
            .map(|(t, _)| ("--encoder-params", *t));
        let sets = self
            .encode
            .encoder_set
            .iter()
            .map(|(t, _)| ("--encoder-set", *t));
        let syncs = self.sync.iter().map(|(t, _)| ("--sync", *t));
        let extractions = [
            ("--extract", &self.extract),
            ("--extract-rpu", &self.extract_rpus),
            ("--extract-hdr10plus", &self.extract_hdr10plus),
        ];
        let extracted = extractions.into_iter().flat_map(|(cli_option, items)| {
            let tracks = items.iter().filter_map(|(subject, _)| subject.track());
            tracks.map(move |track| (cli_option, track))
        });

        listed
            .chain(languages)
            .chain(names)
            .chain(self.dolby_vision.named())
            .chain(downmixes)
            .chain(crops)
            .chain(scales)
            .chain(fel_uses)
            .chain(encoders)
            .chain(levels)
            .chain(lines)
            .chain(sets)
            .chain(syncs)
            .chain(extracted)
            .collect()
    }
}

/// The CLI option that sets `flag`, or the one that clears it
fn flag_option(flag: TrackFlag, set: bool) -> &'static str {
    match (flag, set) {
        (TrackFlag::Default, true) => "--default",
        (TrackFlag::Default, false) => "--no-default",
        (TrackFlag::Forced, true) => "--forced",
        (TrackFlag::Forced, false) => "--no-forced",
        (TrackFlag::HearingImpaired, true) => "--sdh",
        (TrackFlag::HearingImpaired, false) => "--no-sdh",
        (TrackFlag::VisualImpaired, true) => "--visual-impaired",
        (TrackFlag::VisualImpaired, false) => "--no-visual-impaired",
        (TrackFlag::Commentary, true) => "--commentary",
        (TrackFlag::Commentary, false) => "--no-commentary",
        (TrackFlag::Original, true) => "--original",
        (TrackFlag::Original, false) => "--no-original",
        (TrackFlag::TextDescriptions, true) => "--text-descriptions",
        (TrackFlag::TextDescriptions, false) => "--no-text-descriptions",
    }
}

/// The extraction CLI options, mapped onto an extract-only `RemuxSpec` by the
/// extract command
#[derive(clap::Args)]
struct ExtractOpts {
    /// Tracks to write, e.g. 1 or 1:audio.thd
    #[arg(
        value_name = "ID[:PATH]",
        value_parser = parse_extract_item,
        required_unless_present_any = [
            "kind", "attachments", "extract_rpus", "extract_hdr10plus", "extract_chapters",
            "dolby_vision",
            "dv_rpu", "dv_generate", "dv_generate_measured", "dv_crop", "dv_active_area",
            "dv_level6", "dv_cm29", "drop_hdr10plus", "hdr10plus_json", "measure_hdr10plus",
            "encode"
        ]
    )]
    items: Vec<ExtractItem>,

    /// Write every video, audio or subtitle track (repeatable)
    #[arg(long, value_enum, hide_possible_values = true, value_name = "KIND")]
    kind: Vec<Kind>,

    /// Write an attachment
    #[arg(long = "attachment", value_parser = parse_attachment_item, value_name = "ID[:PATH]")]
    attachments: Vec<ExtractItem>,

    /// Write a track's Dolby Vision RPUs
    #[arg(long = "extract-rpu", value_parser = parse_rpu_item, value_name = "ID[:PATH]")]
    extract_rpus: Vec<ExtractItem>,

    /// Write a track's HDR10+ metadata as JSON
    #[arg(long = "extract-hdr10plus", value_parser = parse_hdr10plus_item, value_name = "ID[:PATH]")]
    extract_hdr10plus: Vec<ExtractItem>,

    /// Write the chapters, as text if PATH does not end in .xml
    #[arg(
        long = "extract-chapters",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true
    )]
    extract_chapters: Option<Option<PathBuf>>,

    /// The folder for files without a PATH (default: the input's)
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Replace files that already exist
    #[arg(long)]
    overwrite: bool,

    /// Print the plan without running it
    #[arg(long)]
    dry_run: bool,

    /// An `--encode` writes the encoded track, so its track need not be
    /// listed
    #[command(flatten)]
    encode: EncodeOpts,

    /// A conversion CLI option writes the converted stream, so its track
    /// need not be listed. When the track's metadata files carry every
    /// option, only those files are written: the RPUs carry the Dolby Vision
    /// options, the HDR10+ metadata the HDR10+ ones. Listing the track writes
    /// the stream as well
    #[command(flatten)]
    dolby_vision: DolbyVisionOpts,
}

/// A track or attachment and where it goes; `None` = the derived name
type ExtractItem = (ExtractRef, Option<PathBuf>);

/// The CLI options of the one pass over a video track's stream: where the RPUs
/// come from, the Dolby Vision target, the RPU edits, and the HDR10+ drop
/// or replacement
#[derive(Debug, Default, clap::Args)]
#[command(next_help_heading = "Dolby Vision and HDR10+")]
struct DolbyVisionOpts {
    #[arg(
        long = "dolby-vision",
        value_parser = parse_dolby_vision,
        value_name = "ID:TARGET",
        help = DOLBY_VISION_HELP
    )]
    dolby_vision: Vec<(TrackRef, DvTargetName)>,

    /// Replace the RPUs with those of a file
    #[arg(long = "dv-rpu", value_parser = parse_ref_path, value_name = "ID:PATH")]
    dv_rpu: Vec<(TrackRef, PathBuf)>,

    /// Make Dolby Vision from the track's HDR10+ or an HDR10+ JSON
    #[arg(long = "dv-generate", value_parser = parse_optional_path, value_name = "ID[:PATH]")]
    dv_generate: Vec<(TrackRef, Option<PathBuf>)>,

    /// Make Dolby Vision by measuring the picture (slow)
    #[arg(long = "dv-generate-measured", value_name = "ID")]
    dv_generate_measured: Vec<TrackRef>,

    #[arg(
        long = "dv-peak",
        value_parser = parse_peak,
        value_name = "ID:SOURCE",
        help = DV_PEAK_HELP
    )]
    dv_peak: Vec<(TrackRef, PeakSource)>,

    /// Zero the letterbox offsets, for a picture without black bars
    #[arg(long = "dv-crop", value_name = "ID")]
    dv_crop: Vec<TrackRef>,

    /// Set the letterbox offsets: LEFT,RIGHT,TOP,BOTTOM in pixels
    #[arg(long = "dv-active-area", value_parser = parse_active_area, value_name = "ID:OFFSETS")]
    dv_active_area: Vec<(TrackRef, [u16; 4])>,

    /// Set the L6 fallback values: MAXDML,MINDML,MAXCLL,MAXFALL
    #[arg(long = "dv-level6", value_parser = parse_level6, value_name = "ID:VALUES")]
    dv_level6: Vec<(TrackRef, Level6)>,

    /// Remove the CM v4.0 metadata, leaving CM v2.9
    #[arg(long = "dv-cm29", value_name = "ID")]
    dv_cm29: Vec<TrackRef>,

    /// Remove the HDR10+ metadata
    #[arg(long = "drop-hdr10plus", value_name = "ID")]
    drop_hdr10plus: Vec<TrackRef>,

    /// Replace the HDR10+ metadata with a JSON's
    #[arg(long = "hdr10plus-json", value_parser = parse_ref_path, value_name = "ID:PATH")]
    hdr10plus_json: Vec<(TrackRef, PathBuf)>,

    /// Replace the HDR10+ metadata by measuring the picture (slow)
    #[arg(long = "measure-hdr10plus", value_name = "ID")]
    measure_hdr10plus: Vec<TrackRef>,
}

impl DolbyVisionOpts {
    /// Every track each CLI option names, one CLI option after another
    fn named(&self) -> impl Iterator<Item = (&'static str, TrackRef)> + '_ {
        let with = |cli_option: &'static str| move |track: TrackRef| (cli_option, track);
        let targets = self.dolby_vision.iter().map(|(t, _)| *t);
        let files = self.dv_rpu.iter().map(|(t, _)| *t);
        let generated = self.dv_generate.iter().map(|(t, _)| *t);
        let generated_measured = self.dv_generate_measured.iter().copied();
        let peaks = self.dv_peak.iter().map(|(t, _)| *t);
        let areas = self.dv_active_area.iter().map(|(t, _)| *t);
        let level6 = self.dv_level6.iter().map(|(t, _)| *t);
        let jsons = self.hdr10plus_json.iter().map(|(t, _)| *t);
        let measured = self.measure_hdr10plus.iter().copied();
        targets
            .map(with("--dolby-vision"))
            .chain(files.map(with("--dv-rpu")))
            .chain(generated.map(with("--dv-generate")))
            .chain(generated_measured.map(with("--dv-generate-measured")))
            .chain(peaks.map(with("--dv-peak")))
            .chain(self.dv_crop.iter().copied().map(with("--dv-crop")))
            .chain(areas.map(with("--dv-active-area")))
            .chain(level6.map(with("--dv-level6")))
            .chain(self.dv_cm29.iter().copied().map(with("--dv-cm29")))
            .chain(
                self.drop_hdr10plus
                    .iter()
                    .copied()
                    .map(with("--drop-hdr10plus")),
            )
            .chain(jsons.map(with("--hdr10plus-json")))
            .chain(measured.map(with("--measure-hdr10plus")))
    }

    /// The first CLI option that names `track`
    fn cli_option(&self, track: TrackRef) -> &'static str {
        self.named()
            .find(|(_, t)| *t == track)
            .map_or("--dolby-vision", |(cli_option, _)| cli_option)
    }

    /// Every track a CLI option names, once each, in the order first named
    fn tracks(&self) -> Vec<TrackRef> {
        let mut out: Vec<TrackRef> = Vec::new();
        for (_, track) in self.named() {
            if !out.contains(&track) {
                out.push(track);
            }
        }
        out
    }
}

/// The CLI options of a track's encode
#[derive(Debug, Default, clap::Args)]
#[command(next_help_heading = "Encoding")]
struct EncodeOpts {
    #[arg(
        long = "encode",
        value_parser = parse_encode,
        value_name = "ID:CODEC[,...]",
        help = ENCODE_HELP
    )]
    encode: Vec<(TrackRef, Encode)>,

    #[arg(
        long = "encoder",
        value_parser = parse_encoder,
        value_name = "ID:ENCODER",
        help = ENCODER_HELP
    )]
    encoder: Vec<(TrackRef, VideoEncoder)>,

    /// SVT-AV1 parallelism, 1 to 6; lower is slower but uses less memory
    #[arg(long = "parallelism", value_parser = parse_parallelism, value_name = "ID:LEVEL")]
    parallelism: Vec<(TrackRef, u8)>,

    #[arg(
        long = "encoder-params",
        value_parser = parse_ref_value,
        value_name = "ID:LINE",
        help = ENCODER_PARAMS_HELP
    )]
    encoder_params: Vec<(TrackRef, String)>,

    /// Use parameters saved with `encoder-sets save`
    #[arg(long = "encoder-set", value_parser = parse_ref_value, value_name = "ID:NAME")]
    encoder_set: Vec<(TrackRef, String)>,

    /// The saved sets, read from the store for a job with an
    /// `--encoder-set`
    #[arg(skip)]
    saved_sets: SavedSets,

    /// Mix audio down to 2.0 or 5.1
    #[arg(long = "downmix", value_parser = parse_downmix, value_name = "ID:LAYOUT")]
    downmix: Vec<(TrackRef, Downmix)>,

    /// Crop LEFT,RIGHT,TOP,BOTTOM pixels, or detect the black bars
    #[arg(long = "crop", value_parser = parse_crop, value_name = "ID:CROP")]
    crop: Vec<(TrackRef, Crop)>,

    /// Scale down to fit 1080p, 720p or WIDTHxHEIGHT
    #[arg(long = "scale", value_parser = parse_scale, value_name = "ID:SIZE")]
    scale: Vec<(TrackRef, ScaleToFit)>,

    #[arg(
        long = "fel",
        value_parser = parse_fel,
        value_name = "ID:SOURCE",
        help = FEL_HELP
    )]
    fel: Vec<(TrackRef, FelUse)>,
}

impl EncodeOpts {
    /// Each audio encode with its track, in the order given
    fn audio_encodes(&self) -> impl Iterator<Item = (TrackRef, AudioEncode)> + '_ {
        self.encode
            .iter()
            .filter_map(|(track, encode)| match encode {
                Encode::Audio(encode) => Some((*track, *encode)),
                Encode::Video(_) => None,
            })
    }

    /// Each video encode with its track, in the order given
    fn video_encodes(&self) -> impl Iterator<Item = (TrackRef, VideoEncode)> + '_ {
        self.encode
            .iter()
            .filter_map(|(track, encode)| match encode {
                Encode::Video(encode) => Some((*track, encode.clone())),
                Encode::Audio(_) => None,
            })
    }
}

/// A `--dolby-vision` target as named. A name of the `8.x` family names a
/// profile of an HEVC output, and one of the `10.x` family a profile of an
/// AV1 output. `8.1` and `10.1` both stand for `Profile81`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DvTargetName {
    target: DvTarget,
    /// The codec of the output whose profile the name says. `None` for
    /// `mel` and `none`, whose names hold no profile number. Validation
    /// refuses a MEL in AV1
    codec: Option<VideoCodec>,
}

/// What `--crop` asks of a track's picture
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Crop {
    Offsets(PictureCrop),
    /// The offsets of the picture's black bars. The command finds them
    /// before it plans the job
    Detect,
}

/// The names `--chapter-names` gives a list of chapters
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum NewChapterNames {
    Numbered,
    None,
}

/// A track class as `--kind` names it
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Kind {
    Video,
    Audio,
    Subtitle,
}

impl From<Kind> for TrackKind {
    fn from(kind: Kind) -> TrackKind {
        match kind {
            Kind::Video => TrackKind::Video,
            Kind::Audio => TrackKind::Audio,
            Kind::Subtitle => TrackKind::Subtitle,
        }
    }
}

// The help of the CLI options that need more than one line. The lines keep
// `--help` within 100 columns, since clap wraps none of its own
const ENCODE_HELP: &str = "\
Audio: flac, or opus, aac, eac3 or ac3 with kbps, e.g. 1:opus,256
Video: hevc or av1 with quality[,preset], e.g. 0:hevc,18,slow
Lower quality numbers look better, except with videotoolbox";

const ENCODER_HELP: &str = "\
cpu (default), nvenc, amf, vulkan, vaapi, qsv or videotoolbox;
`devices` lists the ones you have";

const ENCODER_PARAMS_HELP: &str = "\
Set the encoder's own parameters instead of quality and preset,
e.g. \"0:--crf 17 --no-sao\"; `parameters` lists them";

const FEL_HELP: &str = "\
Encode a FEL track's composed picture, or its base-layer alone
(default: composed where the FEL makes the picture brighter)";

const DOLBY_VISION_HELP: &str = "\
Convert to 8.1, 8.4 or mel in HEVC, or 10.1 or 10.4 in AV1;
none removes it, 8.1-mapped and 10.1-mapped keep the mapping";

const DV_PEAK_HELP: &str = "\
Shot peaks for --dv-generate: histogram (default), histogram99,
max-scl or max-scl-luminance; --dv-generate-measured also takes
brightest-block, its default";

const REMUX_HELP: &str = "\
Track ids:
  0, 1, 2   the input's tracks, as `remuxkit-cli probe` lists them
  A0, B0    track 0 of the first and of the second --add
  1.1       a new track that --encode makes from track 1
IDS is a list such as 0,1,A0. Options that take an ID can be repeated.

Examples:
  Keep the video, one audio track and one subtitle:
      remuxkit-cli remux in.mkv -o out.mkv --keep 0,1,4

  Fix a track's language and name in the file itself:
      remuxkit-cli remux in.mkv --in-place --language 1:en --name \"1:Main Audio\"

  Add an English subtitle and make it the default:
      remuxkit-cli remux in.mkv -o out.mkv --add subs.srt --language A0:en --default A0

  Delay a subtitle by half a second:
      remuxkit-cli remux in.mkv -o out.mkv --sync 4:500

  Convert Dolby Vision profile 7 to 8.1, which more players support:
      remuxkit-cli remux in.mkv -o out.mkv --dolby-vision 0:8.1

  Add an AC-3 version of an audio track:
      remuxkit-cli remux in.mkv -o out.mkv --encode 1.1:ac3,640

  Encode the video to HEVC and crop its black bars:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc,18 --crop 0:detect

  Encode the video on an NVIDIA GPU:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc,20 --encoder 0:nvenc";

const EXTRACT_HELP: &str = "\
IDs are the ones `remuxkit-cli probe` lists. Options that take an ID can be repeated.
A track with an encoding or Dolby Vision option is written with it applied.

Examples:
  Write two tracks beside the input, named after it:
      remuxkit-cli extract in.mkv 1 4

  Name the files yourself:
      remuxkit-cli extract in.mkv 1:audio.thd 4:subs.sup

  Write every subtitle into a folder:
      remuxkit-cli extract in.mkv --kind subtitle --dir subs

  Write an audio track as stereo AAC:
      remuxkit-cli extract in.mkv --encode 1:aac,192 --downmix 1:2.0

  Write the video's Dolby Vision RPUs:
      remuxkit-cli extract in.mkv --extract-rpu 0";

const ENCODER_SETS_HELP: &str = "\
Examples:
  Save a set for x265, and encode with it:
      remuxkit-cli encoder-sets save film hevc \"--preset slower --crf 17 --no-sao\"
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc --encoder-set 0:film

  List the sets, and remove one:
      remuxkit-cli encoder-sets
      remuxkit-cli encoder-sets remove film hevc

Sets are kept in remuxkit's settings folder, or in the one REMUXKIT_CONFIG_DIR names.";

const PARAMETERS_HELP: &str = "\
Examples:
  Find SVT-AV1's film grain parameters:
      remuxkit-cli parameters av1 grain

  Encode with parameters of your own:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc --encoder-params \"0:--crf 17 --no-sao\"";

/// "cpu" or "CPU" -> Cpu, "RTX" -> Gpu("RTX"). macOS refuses a GPU's
/// name, since VideoToolbox picks the GPU there
fn parse_decode_on(s: &str) -> Result<DecodeOn, String> {
    if s.eq_ignore_ascii_case("cpu") {
        return Ok(DecodeOn::Cpu);
    }
    if cfg!(target_os = "macos") {
        return Err(format!(
            "`{s}` is not `cpu`, VideoToolbox picks the GPU on macOS"
        ));
    }
    if s.trim().is_empty() {
        return Err("expected `cpu` or a GPU's name".to_owned());
    }

    Ok(DecodeOn::Gpu(s.to_owned()))
}

/// "3:eng" -> (3, "eng"), "A0:en" -> (A0, "en"); the value may be empty
/// ("3:") and may itself contain colons
fn parse_ref_value(s: &str) -> Result<(TrackRef, String), String> {
    let (id, value) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:VALUE, got `{s}`"))?;

    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    Ok((id, value.to_owned()))
}

/// "4" -> (4, None), "4:subs.srt" -> (4, Some("subs.srt"))
fn parse_extract_item(s: &str) -> Result<ExtractItem, String> {
    // `3,10` is how remux's id lists read
    if s.contains(',') && !s.contains(':') {
        return Err(format!("`{s}` is a list, give each id on its own"));
    }

    let (track, path) = parse_optional_path(s)?;
    Ok((ExtractRef::Track(track), path))
}

fn parse_rpu_item(s: &str) -> Result<ExtractItem, String> {
    let (track, path) = parse_optional_path(s)?;
    Ok((ExtractRef::Rpu(track), path))
}

fn parse_hdr10plus_item(s: &str) -> Result<ExtractItem, String> {
    let (track, path) = parse_optional_path(s)?;
    Ok((ExtractRef::Hdr10Plus(track), path))
}

fn parse_attachment_item(s: &str) -> Result<ExtractItem, String> {
    let (id, path) = split_item(s)?;
    Ok((ExtractRef::Attachment(parse_attachment_id(id)?), path))
}

/// `1`, or `#1` as `probe` lists it
fn parse_attachment_id(s: &str) -> Result<u64, String> {
    let id = s.strip_prefix('#').unwrap_or(s);
    id.parse::<u64>()
        .map_err(|_| format!("expected an attachment id, got `{s}`"))
}

/// "0:8.1" -> (0, Profile81 named for HEVC), "0:10.1" -> (0, Profile81
/// named for AV1); the target is required
fn parse_dolby_vision(s: &str) -> Result<(TrackRef, DvTargetName), String> {
    let (id, name) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:TARGET, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;

    let (hevc, av1) = (Some(VideoCodec::Hevc), Some(VideoCodec::Av1));
    let (target, codec) = match name {
        "8.1" => (DvTarget::Profile81, hevc),
        "8.1-mapped" => (DvTarget::Profile81Mapped, hevc),
        "8.4" => (DvTarget::Profile84, hevc),
        "10.1" => (DvTarget::Profile81, av1),
        "10.1-mapped" => (DvTarget::Profile81Mapped, av1),
        "10.4" => (DvTarget::Profile84, av1),
        "mel" => (DvTarget::Mel, None),
        "none" => (DvTarget::Removed, None),
        other => {
            return Err(format!(
                "`{other}` is not a Dolby Vision target, HEVC takes {} and AV1 takes {}",
                dolby_vision_targets(VideoCodec::Hevc),
                dolby_vision_targets(VideoCodec::Av1)
            ));
        }
    };
    Ok((id, DvTargetName { target, codec }))
}

/// The `--dolby-vision` targets an output of `codec` takes
fn dolby_vision_targets(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Hevc => "8.1, 8.1-mapped, mel, 8.4 and none",
        VideoCodec::Av1 => "10.1, 10.1-mapped, 10.4 and none",
    }
}

/// "0:other.rpu.bin" -> (0, "other.rpu.bin"); the path is required
fn parse_ref_path(s: &str) -> Result<(TrackRef, PathBuf), String> {
    match parse_optional_path(s)? {
        (track, Some(path)) => Ok((track, path)),
        (_, None) => Err(format!("expected ID:PATH, got `{s}`")),
    }
}

/// "0" -> (0, None), "0:scenes.json" -> (0, Some("scenes.json"))
fn parse_optional_path(s: &str) -> Result<(TrackRef, Option<PathBuf>), String> {
    let (id, path) = split_item(s)?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    Ok((id, path))
}

/// "0:max-scl" -> (0, MaxScl)
fn parse_peak(s: &str) -> Result<(TrackRef, PeakSource), String> {
    let (id, name) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:SOURCE, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let peak = PeakSource::ALL
        .into_iter()
        .find(|p| p.to_string() == name)
        .ok_or_else(|| {
            format!(
                "`{name}` is not a peak source, expected histogram, histogram99, max-scl, \
                 max-scl-luminance or brightest-block"
            )
        })?;

    Ok((id, peak))
}

/// "0:1,2,3,4" -> (0, [1, 2, 3, 4]): the four numbers are one value
fn parse_four(s: &str, names: &str) -> Result<(TrackRef, [u16; 4]), String> {
    let (id, rest) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:{names}, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let numbers: Vec<u16> = rest
        .split(',')
        .map(|n| {
            n.trim()
                .parse::<u16>()
                .map_err(|_| format!("`{n}` is not a number from 0 to 65535"))
        })
        .collect::<Result<_, _>>()?;
    let four: [u16; 4] = numbers
        .try_into()
        .map_err(|_| format!("expected four numbers as {names}, got `{rest}`"))?;
    Ok((id, four))
}

fn parse_active_area(s: &str) -> Result<(TrackRef, [u16; 4]), String> {
    parse_four(s, "LEFT,RIGHT,TOP,BOTTOM")
}

fn parse_level6(s: &str) -> Result<(TrackRef, Level6), String> {
    let (id, [max, min, cll, fall]) = parse_four(s, "MAXDML,MINDML,MAXCLL,MAXFALL")?;
    Ok((
        id,
        Level6 {
            max_display_mastering_luminance: max,
            min_display_mastering_luminance: min,
            max_content_light_level: cll,
            max_frame_average_light_level: fall,
        },
    ))
}

/// "3:-1500" -> (3, -1500 ms); "3:0,25/23.976" -> (3, stretched by
/// 25000/23976, not shifted)
fn parse_sync(s: &str) -> Result<(TrackRef, TrackSync), String> {
    let expected = || format!("expected ID:SHIFT or ID:SHIFT,STRETCH, got `{s}`");
    let (id, value) = s.split_once(':').ok_or_else(expected)?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;

    let (shift, stretch) = match value.split_once(',') {
        Some((shift, stretch)) => (shift, Some(stretch)),
        None => (value, None),
    };
    if shift.is_empty() || stretch.is_some_and(str::is_empty) {
        return Err(expected());
    }

    let shift_ms = shift
        .parse::<i64>()
        .map_err(|_| format!("`{shift}` is not a whole number of milliseconds"))?;
    let stretch = stretch
        .map(|r| {
            r.parse::<Rational>()
                .map_err(|_| format!("`{r}` is not a ratio like 25/23.976"))
        })
        .transpose()?;

    Ok((id, TrackSync { shift_ms, stretch }))
}

/// "1:flac" -> (1, FLAC); "1:opus,256" -> (1, Opus at 256 kbps);
/// "0:hevc,18,slow" -> (0, HEVC at CRF 18 with the preset `slow`). The
/// codec names are ffprobe's. `hevc` and `av1` make a video encode. Every
/// other codec makes an audio encode
fn parse_encode(s: &str) -> Result<(TrackRef, Encode), String> {
    let expected =
        || format!("expected ID:CODEC, ID:CODEC,KBPS or ID:CODEC,QUALITY[,PRESET], got `{s}`");
    let (id, value) = s.split_once(':').ok_or_else(expected)?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;

    let mut parts = value.split(',');
    let name = parts.next().unwrap_or_default();
    let settings: Vec<&str> = parts.collect();
    if name.is_empty() || settings.contains(&"") {
        return Err(expected());
    }

    let video_codec = VideoCodec::ALL
        .into_iter()
        .find(|codec| codec.probe_name() == name);
    if let Some(codec) = video_codec {
        if id.is_derived() {
            return Err(format!(
                "track {id} cannot be a copy, only audio can be encoded as one"
            ));
        }

        return Ok((id, Encode::Video(parse_video_encode(codec, &settings)?)));
    }

    let codec = AudioCodec::ALL
        .into_iter()
        .find(|codec| codec.probe_name() == name)
        .ok_or_else(|| {
            format!("`{name}` is not a codec, expected flac, opus, aac, eac3, ac3, hevc or av1")
        })?;
    let bitrate_kbps = match settings[..] {
        [] => None,
        [kbps] => {
            let kbps = kbps
                .parse::<u32>()
                .map_err(|_| format!("`{kbps}` is not a whole number of kbps"))?;
            Some(kbps)
        }
        _ => return Err(expected()),
    };

    Ok((
        id,
        Encode::Audio(AudioEncode {
            codec,
            bitrate_kbps,
            downmix: None,
        }),
    ))
}

/// The video encode to `codec` on the CPU. `settings` holds the quality
/// and an optional preset. `add_video_transforms` sets the track's
/// `--encoder` later. It also fills a missing preset with that encoder's
/// default preset. Whether the encoder takes the quality and the preset is
/// validate's to say. Without `settings` the encode has an expert setting
/// of no parameter. `add_video_transforms` puts the parameters of the
/// track's `--encoder-params` or `--encoder-set` into it, and refuses the
/// encode without either
fn parse_video_encode(codec: VideoCodec, settings: &[&str]) -> Result<VideoEncode, String> {
    let encode = |settings| VideoEncode {
        codec,
        encoder: VideoEncoder::Cpu,
        settings,
        crop: None,
        scale: None,
        fel: None,
    };
    let (quality, preset) = match settings {
        [] => {
            return Ok(encode(
                EncoderSettings::expert(EncoderParameters::default()),
            ));
        }
        [quality] => (*quality, None),
        [quality, preset] => (*quality, Some(*preset)),
        _ => {
            let name = codec.probe_name();
            return Err(format!(
                "expected ID:{name},QUALITY or ID:{name},QUALITY,PRESET"
            ));
        }
    };
    let quality = quality
        .parse::<u8>()
        .map_err(|_| match quality.parse::<u64>() {
            Ok(_) => format!("the quality `{quality}` is too high for every encoder"),
            Err(_) => format!("the quality `{quality}` is not a whole number"),
        })?;
    let preset = preset.map(parse_preset).transpose()?;

    Ok(encode(EncoderSettings::simple(quality, preset)))
}

/// "slow" -> x265's `slow`; "6" -> SVT-AV1's 6; "p7" -> NVENC's `p7`
fn parse_preset(s: &str) -> Result<Preset, String> {
    if let Ok(number) = s.parse::<u8>() {
        return Ok(Preset::SvtAv1(number));
    }

    let x265 = (X265Preset::ALL.into_iter()).find(|preset| preset.name() == s);
    let nvenc = (NvencPreset::ALL.into_iter()).find(|preset| preset.name() == s);
    (x265.map(Preset::X265))
        .or(nvenc.map(Preset::Nvenc))
        .ok_or_else(|| {
            format!(
                "`{s}` is not a preset, expected ultrafast, superfast, veryfast, faster, fast, \
                 medium, slow, slower, veryslow or placebo for x265, 0 to 13 for SVT-AV1, or p1 \
                 to p7 for NVENC"
            )
        })
}

/// "hevc" -> HEVC, by ffprobe's name of the codec
fn parse_video_codec(s: &str) -> Result<VideoCodec, String> {
    (VideoCodec::ALL.into_iter())
        .find(|codec| codec.probe_name() == s)
        .ok_or_else(|| format!("`{s}` is not a video codec, expected hevc or av1"))
}

/// "nvenc" -> NVENC, by `VideoEncoder::name`
fn parse_encoder_name(s: &str) -> Result<VideoEncoder, String> {
    (VideoEncoder::ALL.into_iter())
        .find(|encoder| encoder.name() == s)
        .ok_or_else(|| {
            format!(
                "`{s}` is not an encoder, expected cpu, nvenc, amf, vulkan, vaapi, qsv or \
                 videotoolbox"
            )
        })
}

/// "0:3" -> (0, level 3). A level outside SVT-AV1's is refused. Whether
/// the encode takes a level is validate's to say
fn parse_parallelism(s: &str) -> Result<(TrackRef, u8), String> {
    let (id, level) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:LEVEL, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let (first, last) = (SVT_AV1_PARALLELISM.start(), SVT_AV1_PARALLELISM.end());
    let level = (level.parse::<u8>().ok())
        .filter(|level| SVT_AV1_PARALLELISM.contains(level))
        .ok_or_else(|| {
            format!("`{level}` is not a parallelism level, expected {first} to {last}")
        })?;

    Ok((id, level))
}

/// "0:nvenc" -> (0, NVENC). An encoder remuxkit does not run on this
/// platform is refused
fn parse_encoder(s: &str) -> Result<(TrackRef, VideoEncoder), String> {
    let (id, name) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:ENCODER, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let encoder = parse_encoder_name(name)?;
    let here = platform_encoders();
    if !here.contains(&encoder) {
        let names: Vec<&str> = (VideoEncoder::ALL.into_iter())
            .filter(|encoder| here.contains(encoder))
            .map(VideoEncoder::name)
            .collect();
        let listed = match names.split_last() {
            Some((last, [])) => (*last).to_owned(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => String::new(),
        };
        return Err(format!(
            "{} is not supported on this platform, only {listed}",
            encoder.label()
        ));
    }

    Ok((id, encoder))
}

/// "nvenc:3090" -> (NVENC, "3090"). The CPU and VideoToolbox take no GPU's
/// name. macOS refuses every name, since VideoToolbox picks the GPU there
fn parse_encode_gpu(s: &str) -> Result<(VideoEncoder, String), String> {
    if cfg!(target_os = "macos") {
        return Err("VideoToolbox picks the GPU on macOS".to_owned());
    }

    let (encoder, name) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ENCODER:NAME, got `{s}`"))?;
    let encoder = parse_encoder_name(encoder)?;
    match encoder {
        VideoEncoder::Cpu => return Err("the CPU encoder takes no GPU".to_owned()),
        VideoEncoder::VideoToolbox => return Err("VideoToolbox picks its own GPU".to_owned()),
        _ => {}
    }

    if name.trim().is_empty() {
        return Err("expected a GPU's name after the encoder".to_owned());
    }

    Ok((encoder, name.to_owned()))
}

/// "0:0,0,276,276" -> (0, 276 rows off the top and off the bottom);
/// "0:detect" -> (0, the black bars the detection finds)
fn parse_crop(s: &str) -> Result<(TrackRef, Crop), String> {
    if let Some(id) = s.strip_suffix(":detect") {
        let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
        return Ok((id, Crop::Detect));
    }

    let (id, [left, right, top, bottom]) = parse_four(s, "LEFT,RIGHT,TOP,BOTTOM")?;
    let offsets = PictureCrop {
        left,
        right,
        top,
        bottom,
    };

    Ok((id, Crop::Offsets(offsets)))
}

/// "0:composed" -> (0, the composed picture); "0:base-layer" -> (0, the
/// base layer alone)
fn parse_fel(s: &str) -> Result<(TrackRef, FelUse), String> {
    let expected = || format!("expected ID:composed or ID:base-layer, got `{s}`");
    let (id, name) = s.split_once(':').ok_or_else(expected)?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let fel = match name {
        "composed" => FelUse::Composed,
        "base-layer" => FelUse::BaseLayer,
        _ => return Err(expected()),
    };

    Ok((id, fel))
}

/// "0:1920x1080" -> (0, 1920 by 1080); "0:1080p" is 1920 by 1080 and
/// "0:720p" is 1280 by 720
fn parse_scale(s: &str) -> Result<(TrackRef, ScaleToFit), String> {
    let expected = || format!("expected ID:WIDTHxHEIGHT, ID:1080p or ID:720p, got `{s}`");
    let (id, size) = s.split_once(':').ok_or_else(expected)?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;

    if let Some((_, named)) = ScaleToFit::NAMED.iter().find(|(name, _)| *name == size) {
        return Ok((id, *named));
    }

    let (width, height) = size.split_once('x').ok_or_else(expected)?;
    let parse_side = |side: &str| match side.parse::<u32>() {
        Ok(pixels) if pixels > 0 => Ok(pixels),
        _ => Err(format!("`{side}` is not a number of pixels")),
    };
    let (width, height) = (parse_side(width)?, parse_side(height)?);

    Ok((id, ScaleToFit { width, height }))
}

/// "1:2.0" -> (1, Stereo), "1:5.1" -> (1, Surround51)
fn parse_downmix(s: &str) -> Result<(TrackRef, Downmix), String> {
    let (id, layout) = s
        .split_once(':')
        .ok_or_else(|| format!("expected ID:LAYOUT, got `{s}`"))?;
    let id = id.parse::<TrackRef>().map_err(|e| e.to_string())?;
    let downmix = Downmix::ALL
        .into_iter()
        .find(|downmix| downmix.to_string() == layout)
        .ok_or_else(|| format!("`{layout}` is not a downmix, expected 2.0 or 5.1"))?;

    Ok((id, downmix))
}

/// The id before the first colon, the path after it
fn split_item(s: &str) -> Result<(&str, Option<PathBuf>), String> {
    match s.split_once(':') {
        Some((_, "")) => Err(format!("expected ID or ID:PATH, got `{s}`")),
        Some((id, path)) => Ok((id, Some(PathBuf::from(path)))),
        None => Ok((s, None)),
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ColorMode {
    Auto,
    Always,
    Never,
}

fn apply_color(color: ColorMode) {
    match color {
        ColorMode::Auto => {}
        ColorMode::Always => {
            anstream::ColorChoice::Always.write_global();
            console::set_colors_enabled_stderr(true);
        }
        ColorMode::Never => {
            anstream::ColorChoice::Never.write_global();
            console::set_colors_enabled_stderr(false);
        }
    }
}

/// A failure the command has already printed in full. It only sets the
/// exit code
#[derive(Debug)]
pub(crate) struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reported above")
    }
}

impl std::error::Error for Reported {}

fn main() -> std::process::ExitCode {
    // A tool or a measuring child must not start a tokio runtime it never
    // uses
    remuxkit_ffmpeg::run_tool_if_selected();
    remuxkit_core::measure_child::run_if_selected();
    let runtime = tokio::runtime::Runtime::new().expect("the tokio runtime starts");

    match runtime.block_on(run()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) if e.is::<Reported>() => std::process::ExitCode::FAILURE,
        Err(e) => {
            anstream::eprintln!("Error: {e:?}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    match Cli::parse() {
        Cli::Probe {
            path,
            color,
            json,
            details,
        } => {
            apply_color(color);
            let tools = verified(Tools::default()).await?;
            commands::probe::run(&tools, &path, json, details).await?;
        }
        Cli::Remux {
            path,
            output,
            opts,
            tools,
            color,
        } => {
            apply_color(color);
            let tools = verified(tools.resolve()).await?;
            commands::remux::run(&tools, path, output, *opts).await?;
        }
        Cli::Extract {
            path,
            opts,
            tools,
            color,
        } => {
            apply_color(color);
            let tools = verified(tools.resolve()).await?;
            commands::extract::run(&tools, path, opts).await?;
        }
        Cli::Devices { color } => {
            apply_color(color);
            let tools = verified(Tools::default()).await?;
            commands::devices::run(&tools).await;
        }
        Cli::Parameters {
            codec,
            text,
            encoder,
            json,
            color,
        } => {
            apply_color(color);
            commands::parameters::run(codec, encoder, text.as_deref(), json)?;
        }
        Cli::EncoderSets { action, color } => {
            apply_color(color);
            commands::encoder_sets::run(action)?;
        }
        Cli::Licences => print_to_a_reader_that_may_stop(remuxkit_ffmpeg::NOTICES)?,
    }

    Ok(())
}

/// Prints `text`. A reader that stops early, such as `head`, is not an
/// error
pub(crate) fn print_to_a_reader_that_may_stop(text: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    match std::io::stdout().lock().write_all(text.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_definition_is_consistent() {
        use clap::CommandFactory as _;
        Cli::command().debug_assert();
    }

    #[test]
    fn remux_takes_a_chapter_file_or_no_chapters_but_not_both() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let remux = ["remux", "in.mkv", "-o", "out.mkv"];

        let with_file = parse(&[&remux[..], &["--chapters", "list.txt"]].concat());
        let Ok(Cli::Remux { opts, .. }) = with_file else {
            panic!("a chapter file is taken");
        };
        assert_eq!(opts.chapters, Some(PathBuf::from("list.txt")));
        assert!(
            parse(&[&remux[..], &["--chapters", "list.txt", "--no-chapters"]].concat()).is_err()
        );
    }

    /// The path follows an equals sign. A word after a space is the next
    /// argument, so that a track of `extract` is not read as the path
    #[test]
    fn the_chapters_are_extracted_to_a_path_or_to_the_name_after_the_input() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let remux = ["remux", "in.mkv", "-o", "out.mkv"];

        let Ok(Cli::Remux { opts, .. }) = parse(&remux) else {
            panic!("a remux");
        };
        assert_eq!(opts.extract_chapters, None);
        let Ok(Cli::Remux { opts, .. }) = parse(&[&remux[..], &["--extract-chapters"]].concat())
        else {
            panic!("the path may be left out");
        };
        assert_eq!(opts.extract_chapters, Some(None));
        let with_path = [&remux[..], &["--extract-chapters=list.txt"]].concat();
        let Ok(Cli::Remux { opts, .. }) = parse(&with_path) else {
            panic!("a path is taken");
        };
        assert_eq!(opts.extract_chapters, Some(Some(PathBuf::from("list.txt"))));

        let Ok(Cli::Extract { opts, .. }) =
            parse(&["extract", "in.mkv", "--extract-chapters", "4"])
        else {
            panic!("the chapters and a track");
        };
        assert_eq!(opts.extract_chapters, Some(None));
        assert_eq!(opts.items.len(), 1);
        assert!(parse(&["extract", "in.mkv", "--extract-chapters"]).is_ok());
    }

    /// A chapter file states its own names, and no chapters have none to
    /// give. So neither goes with a made list or with new names
    #[test]
    fn remux_makes_and_names_a_list_of_chapters_but_not_beside_a_chapter_file_or_none() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let remux = ["remux", "in.mkv", "-o", "out.mkv"];
        let with = |options: &[&str]| parse(&[&remux[..], options].concat());
        let generate: &[&str] = &["--generate-chapters", "10"];
        let names: &[&str] = &["--chapter-names", "none"];

        let Ok(Cli::Remux { opts, .. }) = with(&[generate, names].concat()) else {
            panic!("marks without names");
        };
        assert_eq!(opts.generate_chapters, NonZeroU32::new(10));
        assert_eq!(opts.chapter_names, Some(NewChapterNames::None));
        let Ok(Cli::Remux { opts, .. }) = with(&["--chapter-names", "numbered"]) else {
            panic!("numbered names");
        };
        assert_eq!(opts.chapter_names, Some(NewChapterNames::Numbered));

        assert!(with(&["--generate-chapters", "0"]).is_err());
        assert!(with(&["--generate-chapters", "2.5"]).is_err());
        assert!(with(&["--chapter-names", "roman"]).is_err());
        let beside: [&[&str]; 2] = [&["--no-chapters"], &["--chapters", "list.txt"]];
        for other in beside {
            assert!(with(&[generate, other].concat()).is_err());
            assert!(with(&[names, other].concat()).is_err());
        }
    }

    #[test]
    fn remux_takes_output_or_in_place_but_not_both() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        assert!(parse(&["remux", "in.mkv", "-o", "out.mkv"]).is_ok());
        assert!(parse(&["remux", "in.mkv", "--in-place"]).is_ok());
        assert!(
            parse(&["remux", "in.mkv"]).is_err(),
            "one of the two is required"
        );
        assert!(
            parse(&["remux", "in.mkv", "--in-place", "-o", "out.mkv"]).is_err(),
            "in place writes no output file"
        );

        let added = ["remux", "in.mkv", "--add", "a.srt", "--keep", "0,A0"];
        assert!(parse(&[&added[..], &["-o", "out.mkv"]].concat()).is_ok());
        assert!(
            parse(&[&added[..], &["--in-place"]].concat()).is_err(),
            "an added file needs a remux"
        );
    }

    #[test]
    fn attachment_cli_options_parse_and_apply_in_place() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--drop-attachment",
            "1,2",
            "--attach",
            "a.ttf",
            "--attach",
            "b.ttf",
            "--cover",
            "c.png",
        ]) else {
            panic!("the attachment CLI options parse");
        };
        assert_eq!(opts.drop_attachments, [1, 2]);
        assert_eq!(opts.attach, [PathBuf::from("a.ttf"), "b.ttf".into()]);
        assert_eq!(opts.cover, [PathBuf::from("c.png")]);

        assert!(
            parse(&[
                "remux",
                "in.mkv",
                "--in-place",
                "--drop-attachment",
                "1",
                "--cover",
                "c.png"
            ])
            .is_ok(),
            "attachment edits apply in place"
        );
    }

    #[test]
    fn parses_ref_values() {
        let input = |id| TrackRef::input(id);
        assert_eq!(parse_ref_value("3:eng"), Ok((input(3), "eng".to_owned())));
        assert_eq!(parse_ref_value("0:"), Ok((input(0), String::new())));
        assert_eq!(
            parse_ref_value("A0:en"),
            Ok((TrackRef::new(1, 0), "en".to_owned()))
        );
        assert_eq!(
            parse_ref_value("2:Director's Commentary: Take 1"),
            Ok((input(2), "Director's Commentary: Take 1".to_owned())),
            "only the first colon splits"
        );
        assert!(parse_ref_value("eng").is_err());
        assert!(parse_ref_value("x:eng").is_err());
    }

    #[test]
    fn parses_the_decode_on_cli_option() {
        assert_eq!(parse_decode_on("cpu"), Ok(DecodeOn::Cpu));
        assert_eq!(parse_decode_on("CPU"), Ok(DecodeOn::Cpu));
        if cfg!(target_os = "macos") {
            assert!(parse_decode_on("RTX").is_err());
        } else {
            assert_eq!(parse_decode_on("RTX"), Ok(DecodeOn::Gpu("RTX".to_owned())));
            assert!(parse_decode_on(" ").is_err());
        }
    }

    #[test]
    fn parses_syncs() {
        let sync = |shift_ms, stretch: Option<&str>| TrackSync {
            shift_ms,
            stretch: stretch.map(|r| r.parse().unwrap()),
        };
        let input = TrackRef::input;

        assert_eq!(parse_sync("3:250"), Ok((input(3), sync(250, None))));
        assert_eq!(parse_sync("3:+250"), Ok((input(3), sync(250, None))));
        assert_eq!(parse_sync("3:-1500"), Ok((input(3), sync(-1500, None))));
        assert_eq!(
            parse_sync("A0:0,25/23.976"),
            Ok((TrackRef::new(1, 0), sync(0, Some("25000/23976"))))
        );
        assert_eq!(
            parse_sync("3:-1500,1.001"),
            Ok((input(3), sync(-1500, Some("1001/1000"))))
        );

        for bad in ["3", "3:", "3:,25/24", "3:250,", "x:250"] {
            assert!(parse_sync(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_sync("3:1.5"),
            Err("`1.5` is not a whole number of milliseconds".to_owned())
        );
        assert_eq!(
            parse_sync("3:250,fast"),
            Err("`fast` is not a ratio like 25/23.976".to_owned())
        );
    }

    #[test]
    fn parses_encodes() {
        let encode = |codec, bitrate_kbps| {
            Encode::Audio(AudioEncode {
                codec,
                bitrate_kbps,
                downmix: None,
            })
        };
        let input = TrackRef::input;

        assert_eq!(
            parse_encode("1:flac"),
            Ok((input(1), encode(AudioCodec::Flac, None)))
        );
        assert_eq!(
            parse_encode("A0:opus,256"),
            Ok((TrackRef::new(1, 0), encode(AudioCodec::Opus, Some(256))))
        );
        for (name, codec) in [
            ("aac", AudioCodec::Aac),
            ("eac3", AudioCodec::Eac3),
            ("ac3", AudioCodec::Ac3),
        ] {
            assert_eq!(
                parse_encode(&format!("2:{name},640")),
                Ok((input(2), encode(codec, Some(640))))
            );
        }
        assert_eq!(
            parse_encode("1:opus"),
            Ok((input(1), encode(AudioCodec::Opus, None))),
            "the missing rate is validate's to refuse"
        );
        assert_eq!(
            parse_encode("1:mp3,320"),
            Err(
                "`mp3` is not a codec, expected flac, opus, aac, eac3, ac3, hevc or av1".to_owned()
            )
        );
        assert_eq!(
            parse_encode("1:opus,256k"),
            Err("`256k` is not a whole number of kbps".to_owned())
        );
        assert!(parse_encode("x:flac").is_err());
        for bad in ["1", "1:", "1:opus,", "1:,256", "1:opus,256,slow"] {
            assert_eq!(
                parse_encode(bad),
                Err(format!(
                    "expected ID:CODEC, ID:CODEC,KBPS or ID:CODEC,QUALITY[,PRESET], got `{bad}`"
                ))
            );
        }
    }

    #[test]
    fn parses_video_encodes() {
        let encode = |codec, quality, preset| {
            Encode::Video(VideoEncode {
                codec,
                encoder: VideoEncoder::Cpu,
                settings: EncoderSettings::simple(quality, preset),
                crop: None,
                scale: None,
                fel: None,
            })
        };
        let input = TrackRef::input;
        let slow = Some(Preset::X265(X265Preset::Slow));

        assert_eq!(
            parse_encode("0:hevc,18,slow"),
            Ok((input(0), encode(VideoCodec::Hevc, 18, slow)))
        );
        let six = Some(Preset::SvtAv1(6));
        assert_eq!(
            parse_encode("0:av1,28,6"),
            Ok((input(0), encode(VideoCodec::Av1, 28, six)))
        );
        let p7 = Some(Preset::Nvenc(NvencPreset::P7));
        assert_eq!(
            parse_encode("0:hevc,22,p7"),
            Ok((input(0), encode(VideoCodec::Hevc, 22, p7)))
        );

        // a missing preset stays missing until add_video_transforms knows the
        // encoder
        assert_eq!(
            parse_encode("0:hevc,20"),
            Ok((input(0), encode(VideoCodec::Hevc, 20, None)))
        );

        // the other encoder's preset and a quality out of range are
        // validate's to refuse
        assert_eq!(
            parse_encode("0:av1,99,slow"),
            Ok((input(0), encode(VideoCodec::Av1, 99, slow)))
        );

        // the codec alone waits for the track's `--encoder-params` or
        // `--encoder-set`
        let of_a_line = VideoEncode {
            codec: VideoCodec::Hevc,
            encoder: VideoEncoder::Cpu,
            settings: EncoderSettings::expert(EncoderParameters::default()),
            crop: None,
            scale: None,
            fel: None,
        };
        assert_eq!(
            parse_encode("0:hevc"),
            Ok((input(0), Encode::Video(of_a_line)))
        );
        assert_eq!(
            parse_encode("0:hevc,18,slow,more"),
            Err("expected ID:hevc,QUALITY or ID:hevc,QUALITY,PRESET".to_owned())
        );
        assert_eq!(
            parse_encode("0:hevc,high"),
            Err("the quality `high` is not a whole number".to_owned())
        );
        assert_eq!(
            parse_encode("0:hevc,300"),
            Err("the quality `300` is too high for every encoder".to_owned())
        );
        assert_eq!(
            parse_encode("0:hevc,18,snail"),
            Err(
                "`snail` is not a preset, expected ultrafast, superfast, veryfast, faster, fast, \
                 medium, slow, slower, veryslow or placebo for x265, 0 to 13 for SVT-AV1, or p1 \
                 to p7 for NVENC"
                    .to_owned()
            )
        );
        assert_eq!(
            parse_encode("0.1:hevc,18"),
            Err("track 0.1 cannot be a copy, only audio can be encoded as one".to_owned())
        );
    }

    #[test]
    fn parses_encoders_and_their_gpus() {
        // this platform's first GPU encoder, after the CPU
        let gpu_encoder = platform_encoders()[1];
        assert_eq!(
            parse_encoder(&format!("0:{}", gpu_encoder.name())),
            Ok((TrackRef::input(0), gpu_encoder))
        );
        assert_eq!(
            parse_encoder("0:NVENC"),
            Err(
                "`NVENC` is not an encoder, expected cpu, nvenc, amf, vulkan, vaapi, qsv or \
                 videotoolbox"
                    .to_owned()
            )
        );
        assert!(parse_encoder("nvenc").is_err());

        if cfg!(target_os = "macos") {
            assert!(parse_encode_gpu("nvenc:3090").is_err());
            return;
        }

        assert_eq!(
            parse_encode_gpu("nvenc:3090"),
            Ok((VideoEncoder::Nvenc, "3090".to_owned()))
        );
        // a GPU's name may hold a colon
        assert_eq!(
            parse_encode_gpu("amf:GPU: 2"),
            Ok((VideoEncoder::Amf, "GPU: 2".to_owned()))
        );
        assert_eq!(
            parse_encode_gpu("cpu:3090"),
            Err("the CPU encoder takes no GPU".to_owned())
        );
        assert_eq!(
            parse_encode_gpu("videotoolbox:M3"),
            Err("VideoToolbox picks its own GPU".to_owned())
        );
        assert!(parse_encode_gpu("nvenc: ").is_err());
        assert!(parse_encode_gpu("3090").is_err());
    }

    #[test]
    fn parses_crops_and_scales() {
        let input = TrackRef::input;
        let crop = PictureCrop {
            left: 0,
            right: 2,
            top: 276,
            bottom: 278,
        };
        assert_eq!(
            parse_crop("0:0,2,276,278"),
            Ok((input(0), Crop::Offsets(crop)))
        );
        assert_eq!(parse_crop("0:detect"), Ok((input(0), Crop::Detect)));
        assert!(parse_crop("x:detect").is_err());
        assert_eq!(
            parse_crop("0:276"),
            Err("expected four numbers as LEFT,RIGHT,TOP,BOTTOM, got `276`".to_owned())
        );

        let fit = |width, height| ScaleToFit { width, height };
        assert_eq!(parse_scale("0:1280x536"), Ok((input(0), fit(1280, 536))));
        assert_eq!(parse_scale("0:1080p"), Ok((input(0), fit(1920, 1080))));
        assert_eq!(parse_scale("0:720p"), Ok((input(0), fit(1280, 720))));
        assert_eq!(
            parse_scale("0:0x720"),
            Err("`0` is not a number of pixels".to_owned())
        );
        for bad in ["0", "0:", "0:480p", "0:1280"] {
            assert_eq!(
                parse_scale(bad),
                Err(format!(
                    "expected ID:WIDTHxHEIGHT, ID:1080p or ID:720p, got `{bad}`"
                ))
            );
        }
    }

    #[test]
    fn parses_fel_uses() {
        let input = TrackRef::input;
        assert_eq!(parse_fel("0:composed"), Ok((input(0), FelUse::Composed)));
        assert_eq!(parse_fel("0:base-layer"), Ok((input(0), FelUse::BaseLayer)));
        assert!(parse_fel("x:composed").is_err());
        for bad in ["0", "0:", "0:baked", "0:base_layer"] {
            assert_eq!(
                parse_fel(bad),
                Err(format!(
                    "expected ID:composed or ID:base-layer, got `{bad}`"
                ))
            );
        }
    }

    #[test]
    fn parses_downmixes() {
        let input = TrackRef::input;

        assert_eq!(parse_downmix("1:2.0"), Ok((input(1), Downmix::Stereo)));
        assert_eq!(parse_downmix("1:5.1"), Ok((input(1), Downmix::Surround51)));
        assert_eq!(
            parse_downmix("1:7.1"),
            Err("`7.1` is not a downmix, expected 2.0 or 5.1".to_owned())
        );
        assert!(parse_downmix("1").is_err());
    }

    #[test]
    fn an_encode_is_a_remux_and_an_extract_cli_option() {
        let input = TrackRef::input;
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--encode",
            "1:flac",
            "--encode",
            "2:ac3,640",
            "--downmix",
            "1:5.1",
        ]) else {
            panic!("the encode CLI options parse");
        };
        assert_eq!(opts.encode.encode.len(), 2);
        assert_eq!(opts.encode.downmix, [(input(1), Downmix::Surround51)]);
        assert!(
            parse(&["extract", "in.mkv", "--encode", "1:flac"]).is_ok(),
            "the encode alone names what to write"
        );

        // this platform's first GPU encoder, after the CPU
        let gpu_encoder = platform_encoders()[1];
        let encoder = format!("0:{}", gpu_encoder.name());
        let Ok(Cli::Extract { opts, .. }) = parse(&[
            "extract",
            "in.mkv",
            "--encode",
            "0:hevc,18",
            "--crop",
            "0:0,0,276,276",
            "--scale",
            "0:1080p",
            "--fel",
            "0:composed",
            "--encoder",
            encoder.as_str(),
            "--parallelism",
            "0:3",
        ]) else {
            panic!("the video encode CLI options parse");
        };
        assert_eq!(opts.encode.video_encodes().count(), 1);
        assert_eq!(opts.encode.crop.len(), 1);
        assert_eq!(opts.encode.scale.len(), 1);
        assert_eq!(opts.encode.fel, [(input(0), FelUse::Composed)]);
        assert_eq!(opts.encode.encoder, [(input(0), gpu_encoder)]);
        assert_eq!(opts.encode.parallelism, [(input(0), 3)]);
    }

    #[test]
    fn a_level_of_parallelism_goes_from_1_to_6() {
        let input = TrackRef::input;
        assert_eq!(parse_parallelism("0:1"), Ok((input(0), 1)));
        assert_eq!(parse_parallelism("2:6"), Ok((input(2), 6)));
        assert_eq!(
            parse_parallelism("0:7"),
            Err("`7` is not a parallelism level, expected 1 to 6".to_owned())
        );
        assert!(parse_parallelism("0:fast").is_err());
        assert!(parse_parallelism("3").is_err());
    }

    #[test]
    fn an_encoder_of_another_platform_is_refused() {
        let here = platform_encoders();
        let elsewhere = (VideoEncoder::ALL.into_iter())
            .find(|encoder| !here.contains(encoder))
            .expect("no platform runs every encoder");
        let refused = parse_encoder(&format!("0:{}", elsewhere.name())).unwrap_err();
        assert!(refused.starts_with(&format!(
            "{} is not supported on this platform",
            elsewhere.label()
        )));
        assert!(parse_encoder("0:cpu").is_ok());
    }

    #[test]
    fn only_the_commands_that_run_jobs_take_a_decoder() {
        let takes = |args: &[&str]| {
            let decode_on = ["--decode-on", "cpu"];
            let args = ["remuxkit-cli"].iter().chain(args).chain(&decode_on);
            Cli::try_parse_from(args).is_ok()
        };
        assert!(takes(&["remux", "in.mkv", "-o", "out.mkv"]));
        assert!(takes(&["extract", "in.mkv", "1"]));
        assert!(!takes(&["probe", "in.mkv"]));
        assert!(!takes(&["devices"]));
    }

    #[test]
    fn a_later_encode_gpu_of_an_encoder_replaces_an_earlier_one() {
        if cfg!(target_os = "macos") {
            return;
        }

        let args = [
            "remuxkit-cli",
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--encode-gpu",
            "nvenc:first",
            "--encode-gpu",
            "amf:Radeon",
            "--encode-gpu",
            "nvenc:second",
        ];
        let Ok(Cli::Remux { tools, .. }) = Cli::try_parse_from(args) else {
            panic!("--encode-gpu parses");
        };
        let named: Vec<(VideoEncoder, String)> = tools.resolve().encode_gpus.into_iter().collect();
        assert_eq!(
            named,
            [
                (VideoEncoder::Nvenc, "second".to_owned()),
                (VideoEncoder::Amf, "Radeon".to_owned())
            ]
        );
    }

    #[test]
    fn a_sync_is_a_remux_cli_option() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        // a negative shift after the colon is a value, not a CLI option
        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--sync",
            "4:-1500",
            "--sync",
            "5:0,25/24",
        ]) else {
            panic!("the sync CLI options parse");
        };
        assert_eq!(opts.sync.len(), 2);
        assert_eq!(opts.sync[0].1.shift_ms, -1500);

        assert!(
            parse(&["remux", "in.mkv", "--in-place", "--sync", "4:250"]).is_err(),
            "an edit in place cannot move timestamps"
        );
    }

    #[test]
    fn parses_extract_items() {
        let input = |id| ExtractRef::Track(TrackRef::input(id));
        assert_eq!(parse_extract_item("4"), Ok((input(4), None)));
        assert_eq!(
            parse_extract_item("4:subs.srt"),
            Ok((input(4), Some(PathBuf::from("subs.srt"))))
        );
        assert_eq!(
            parse_extract_item("A0:D:\\subs\\x.srt"),
            Ok((
                ExtractRef::Track(TrackRef::new(1, 0)),
                Some(PathBuf::from("D:\\subs\\x.srt"))
            )),
            "the first colon ends the id"
        );
        assert!(parse_extract_item("4:").is_err());
        assert!(parse_extract_item("x").is_err());
        assert!(parse_extract_item("subs.srt").is_err());

        assert_eq!(
            parse_attachment_item("1"),
            Ok((ExtractRef::Attachment(1), None))
        );
        assert_eq!(
            parse_attachment_item("2:fonts/a.ttf"),
            Ok((
                ExtractRef::Attachment(2),
                Some(PathBuf::from("fonts/a.ttf"))
            ))
        );
        assert!(parse_attachment_item("A0").is_err(), "no letters");
        assert!(parse_attachment_item("1:").is_err());
    }

    #[test]
    fn parses_dolby_vision_targets() {
        let named = |target, codec| DvTargetName { target, codec };
        let (hevc, av1) = (Some(VideoCodec::Hevc), Some(VideoCodec::Av1));
        assert_eq!(
            parse_dolby_vision("0:8.1"),
            Ok((TrackRef::input(0), named(DvTarget::Profile81, hevc)))
        );
        assert_eq!(
            parse_dolby_vision("A0:8.1"),
            Ok((TrackRef::new(1, 0), named(DvTarget::Profile81, hevc)))
        );
        // each family names the profiles of one codec's output
        for (word, target, codec) in [
            ("8.1-mapped", DvTarget::Profile81Mapped, hevc),
            ("8.4", DvTarget::Profile84, hevc),
            ("10.1", DvTarget::Profile81, av1),
            ("10.1-mapped", DvTarget::Profile81Mapped, av1),
            ("10.4", DvTarget::Profile84, av1),
            ("mel", DvTarget::Mel, None),
            ("none", DvTarget::Removed, None),
        ] {
            assert_eq!(
                parse_dolby_vision(&format!("1:{word}")),
                Ok((TrackRef::input(1), named(target, codec)))
            );
        }
        assert!(
            parse_dolby_vision("0:10.0").is_err(),
            "a P5 track comes out as 10.0 kept, and no conversion makes it"
        );
        assert!(
            parse_dolby_vision("0:keep").is_err(),
            "the edit CLI options alone keep the profile"
        );
        assert!(parse_dolby_vision("0").is_err(), "the target is required");
        assert!(parse_dolby_vision("0:8").is_err());
        assert!(parse_dolby_vision("0:5").is_err());
        assert!(parse_dolby_vision("x:8.1").is_err());
        assert!(
            parse_dolby_vision("0:8.1,1:8.1").is_err(),
            "the CLI option repeats, it takes no list"
        );
    }

    #[test]
    fn parses_the_edit_cli_options() {
        assert_eq!(
            parse_active_area("0:0,0,280,280"),
            Ok((TrackRef::input(0), [0, 0, 280, 280]))
        );
        assert_eq!(
            parse_level6("A0:4000, 50, 1000, 400"),
            Ok((
                TrackRef::new(1, 0),
                Level6 {
                    max_display_mastering_luminance: 4000,
                    min_display_mastering_luminance: 50,
                    max_content_light_level: 1000,
                    max_frame_average_light_level: 400,
                }
            ))
        );
        assert!(parse_active_area("0:0,0,280").is_err(), "four numbers");
        assert!(parse_active_area("0:0,0,280,280,1").is_err());
        assert!(parse_active_area("0:0,0,x,280").is_err());
        assert!(parse_level6("0").is_err());

        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--dv-crop",
            "0",
            "--dv-cm29",
            "0",
            "--drop-hdr10plus",
            "1",
        ]) else {
            panic!("the CLI options parse");
        };
        assert_eq!(
            opts.dolby_vision.tracks(),
            [TrackRef::input(0), TrackRef::input(1)]
        );
        assert!(parse(&["extract", "in.mkv", "--dv-crop", "0"]).is_ok());
    }

    #[test]
    fn extract_takes_items_or_a_kind() {
        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));

        assert!(parse(&["extract", "in.mkv", "4", "1:audio.thd"]).is_ok());
        assert!(parse(&["extract", "in.mkv", "--kind", "subtitle", "--dir", "subs"]).is_ok());
        assert!(parse(&["extract", "in.mkv", "--attachment", "1"]).is_ok());
        assert!(parse(&["extract", "in.mkv", "--dolby-vision", "0:8.1"]).is_ok());
        assert!(parse(&["extract", "in.mkv"]).is_err(), "nothing named");
        assert!(
            parse(&["extract", "in.mkv", "4", "-o", "out.mkv"]).is_err(),
            "no container is written"
        );

        let Ok(Cli::Extract { opts, .. }) = parse(&[
            "extract",
            "in.mkv",
            "4",
            "--kind",
            "audio",
            "--kind",
            "subtitle",
            "--overwrite",
        ]) else {
            panic!("items and kinds combine");
        };
        assert_eq!(opts.items, [(ExtractRef::Track(TrackRef::input(4)), None)]);
        assert_eq!(opts.kind, [Kind::Audio, Kind::Subtitle]);
        assert!(opts.overwrite);

        // remux takes the same items
        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "--in-place",
            "--extract",
            "4",
            "--extract",
            "A0:a.ac3",
            "--extract-attachment",
            "2",
            "--extract-dir",
            "x",
        ]) else {
            panic!("the remux CLI options parse");
        };
        assert_eq!(
            opts.extract,
            [
                (ExtractRef::Track(TrackRef::input(4)), None),
                (
                    ExtractRef::Track(TrackRef::new(1, 0)),
                    Some(PathBuf::from("a.ac3"))
                )
            ]
        );
        assert_eq!(
            opts.extract_attachments,
            [(ExtractRef::Attachment(2), None)]
        );
        assert_eq!(opts.extract_dir, Some(PathBuf::from("x")));
    }

    #[test]
    fn parses_the_source_and_metadata_cli_options() {
        assert_eq!(
            parse_peak("0:max-scl"),
            Ok((TrackRef::input(0), PeakSource::MaxScl))
        );
        assert!(parse_peak("0:max").is_err());
        assert!(parse_ref_path("0").is_err(), "the path is required");

        let parse = |args: &[&str]| Cli::try_parse_from(["remuxkit-cli"].iter().chain(args));
        let Ok(Cli::Extract { opts, .. }) = parse(&[
            "extract",
            "in.mkv",
            "--extract-rpu",
            "0",
            "--extract-hdr10plus",
            "0:out.json",
        ]) else {
            panic!("the metadata alone names what to write");
        };
        assert_eq!(
            opts.extract_rpus,
            [(ExtractRef::Rpu(TrackRef::input(0)), None)]
        );
        assert_eq!(
            opts.extract_hdr10plus,
            [(
                ExtractRef::Hdr10Plus(TrackRef::input(0)),
                Some(PathBuf::from("out.json"))
            )]
        );

        let Ok(Cli::Remux { opts, .. }) = parse(&[
            "remux",
            "in.mkv",
            "-o",
            "out.mkv",
            "--dv-generate",
            "0:scenes.json",
            "--dv-peak",
            "0:histogram99",
            "--hdr10plus-json",
            "1:other.json",
            "--dv-rpu",
            "2:other.rpu.bin",
        ]) else {
            panic!("the source CLI options parse");
        };
        assert_eq!(
            opts.dolby_vision.dv_generate,
            [(TrackRef::input(0), Some(PathBuf::from("scenes.json")))]
        );
        assert_eq!(
            opts.dolby_vision.tracks(),
            [TrackRef::input(2), TrackRef::input(0), TrackRef::input(1)]
        );
        assert!(parse(&["extract", "in.mkv", "--dv-generate", "0"]).is_ok());
        assert!(parse(&["extract", "in.mkv", "--measure-hdr10plus", "0"]).is_ok());
        assert!(parse(&["extract", "in.mkv", "--dv-generate-measured", "0"]).is_ok());
    }
}
