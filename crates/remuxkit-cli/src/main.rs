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
    about = "A toolkit for working with video files"
)]
enum Cli {
    /// Inspect a media file and print its tracks
    Probe {
        /// The media file to inspect
        path: PathBuf,

        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,

        /// Print the probe result as JSON
        #[arg(long)]
        json: bool,

        /// After the table, print everything the probe knows of each track
        #[arg(long, conflicts_with = "json")]
        details: bool,
    },

    /// Produce a new MKV from an existing one, or from bare streams
    ///
    /// Tracks are addressed by the `#N` ids shown by `probe`; an added
    /// file's tracks carry its letter, `A0` being the first `--add`'s
    /// track 0 and `B0` the second's. `1.1` is the first track derived
    /// from track 1, a new track that an `--encode` makes. Attachments
    /// have ids of their own, listed by `probe` after the tracks. Id lists
    /// are comma-separated (`--keep 0,1,A0`); list CLI options may also be
    /// repeated.
    #[command(
        after_help = REMUX_EXAMPLES,
        group(clap::ArgGroup::new("destination").args(["output", "in_place"]).required(true))
    )]
    Remux {
        /// The media file to remux
        path: PathBuf,

        /// Where to write the new file
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Boxed to keep the subcommand enum small
        #[command(flatten)]
        opts: Box<RemuxOpts>,

        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// Write tracks of a Matroska or MP4 file to files of their own
    ///
    /// Tracks are addressed by the `#N` ids shown by `probe`.
    /// One named without a path is written beside the
    /// input as `<input>[.<lang>][.forced][.sdh].<ext>`, `in.en.sdh.sup`
    /// for an English SDH subtitle of `in.mkv`. A track whose name an
    /// earlier track of the file would also get carries its id before the
    /// extension, `in.en.2.aac`. Ids are given apart, not as a list.
    #[command(after_help = EXTRACT_EXAMPLES)]
    Extract {
        /// The Matroska or MP4 file to read; a bare HEVC stream or an IVF
        /// file gives its RPUs and HDR10+ metadata, or its stream converted
        path: PathBuf,

        #[command(flatten)]
        opts: ExtractOpts,

        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List what this machine decodes and encodes on
    ///
    /// Each GPU encoder is tried on each GPU with one frame of HEVC, then
    /// of AV1 where remuxkit offers it. A codec a GPU refuses follows its
    /// line, dimmed, with the reason. Each GPU's decode is tried on a short
    /// 10-bit clip of each codec. `--decode-on` takes `cpu`, or any part of
    /// one listed GPU's name. `--encode-gpu` takes an encoder and any part of a
    /// listed GPU's name.
    Devices {
        #[command(flatten)]
        tools: ToolArgs,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List the parameters an encoder takes in `--encoder-params`
    ///
    /// Each parameter comes with what its value may be, its default and
    /// what it does, under the headings of its encoder. The list is made
    /// for the exact version of the encoder that remuxkit links. A
    /// parameter that remuxkit sets from the job is listed with the reason
    /// a line cannot set it.
    #[command(after_help = PARAMETERS_EXAMPLES)]
    Parameters {
        /// The codec the encoder writes: `hevc` or `av1`
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// Keep the parameters whose name or description holds this text
        text: Option<String>,

        /// The encoder whose parameters to list: `cpu`, `nvenc`, `amf`,
        /// `vulkan`, `vaapi`, `qsv` or `videotoolbox`. `cpu` is x265 for
        /// HEVC and SVT-AV1 for AV1
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,

        /// Print the parameters as JSON
        #[arg(long)]
        json: bool,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto)]
        color: ColorMode,
    },

    /// List the saved sets of encoder parameters, save one or remove one
    ///
    /// A saved set is a line of an encoder's parameters under a name. A
    /// track's `--encoder-set` gives it to an encode. Each encoder has its
    /// own sets. They are kept in `encoder-sets.json`, in remuxkit's folder
    /// among your settings or in the folder that the environment variable
    /// `REMUXKIT_CONFIG_DIR` names.
    #[command(after_help = ENCODER_SETS_EXAMPLES)]
    EncoderSets {
        #[command(subcommand)]
        action: Option<SetsAction>,

        /// When to color the output
        #[arg(long, value_enum, default_value_t = ColorMode::Auto, global = true)]
        color: ColorMode,
    },

    /// Print remuxkit's licence and the notices of what its binaries link
    /// and embed
    Licences,
}

#[derive(clap::Subcommand)]
enum SetsAction {
    /// Save a line of parameters as a set of its encoder
    Save {
        /// The name to save the set under
        name: String,

        /// The codec the encoder writes: `hevc` or `av1`
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// The parameters as one argument, in quotes. They are written
        /// as `--encoder-params` takes them after its `ID:`
        #[arg(allow_hyphen_values = true)]
        line: String,

        /// The encoder the set is for: `cpu`, `nvenc`, `amf`, `vulkan`,
        /// `vaapi`, `qsv` or `videotoolbox`
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,

        /// Save over the encoder's set of that name
        #[arg(long)]
        replace: bool,
    },

    /// Remove a set
    Remove {
        /// The set's name
        name: String,

        /// The codec of the set's encoder: `hevc` or `av1`
        #[arg(value_parser = parse_video_codec)]
        codec: VideoCodec,

        /// The encoder the set is for
        #[arg(long, value_parser = parse_encoder_name, default_value = "cpu", value_name = "ENCODER")]
        encoder: VideoEncoder,
    },
}

/// What decodes a video track, and the GPU each GPU encoder runs on
#[derive(clap::Args)]
struct ToolArgs {
    /// What decodes a track for a measurement, an encode or a bake. `cpu` is
    /// the CPU. Any part of a GPU's name picks that GPU. The `devices`
    /// command lists the GPUs. By default the first discrete GPU decodes. A
    /// GPU whose trial decodes a test clip into wrong frames is passed over.
    /// So is a GPU that decodes no AV1, for an AV1 track. Direct3D 11 or
    /// VA-API then decodes, else the CPU. `devices` shows what decodes each
    /// codec, and why. A GPU named here that does not decode a track the
    /// job decodes fails the job before its first step.
    /// On macOS VideoToolbox picks the GPU, so the value can only be `cpu`.
    /// An HDR10+ measurement runs on the GPU that decodes through Vulkan.
    /// Through another API, or on the CPU, the first discrete GPU measures.
    /// The CPU measures with `cpu`. It also measures in place of an
    /// integrated GPU, unless the GPU is Apple's
    #[arg(long, value_name = "cpu|NAME", value_parser = parse_decode_on)]
    decode_on: Option<DecodeOn>,

    /// The GPU a GPU encoder runs on, as `ENCODER:NAME`: `--encode-gpu
    /// nvenc:3090`. Any part of one GPU's name picks that GPU. The `devices`
    /// command lists the encoders and the names. By default an encoder runs
    /// on the GPU that `devices` marks `default`, and an AV1 encode on the
    /// first GPU that encodes AV1, which may be another. On macOS
    /// VideoToolbox picks the GPU, so macOS refuses `--encode-gpu`
    /// (repeatable)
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

    /// The tools, once each one starts. A spinner shows while they are
    /// checked, since the check starts the tools in turn, and lists the
    /// GPUs when one is named
    async fn verified(self) -> anyhow::Result<Tools> {
        let tools = self.resolve();
        let checking = progress::spinner("Checking the tools…");
        tools.verify().await?;
        checking.finish_and_clear();

        Ok(tools)
    }
}

/// The remux edits, mapped onto a `RemuxSpec` by the remux command
#[derive(clap::Args)]
struct RemuxOpts {
    /// Borrow every track of another file, after the input's (repeatable);
    /// its tracks are `A0`, `A1`… for the first `--add`, `B0`… for the second
    #[arg(long, value_name = "FILE", conflicts_with = "in_place")]
    add: Vec<PathBuf>,

    /// Comma-separated track ids to keep, in output order (default: all
    /// tracks, source order, added files last); e.g. `--keep 0,1,4,A0`
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    keep: Option<Vec<TrackRef>>,

    /// Comma-separated ids to make the default of their class; the flag
    /// is cleared on the other kept tracks of the same class
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    default: Vec<TrackRef>,

    /// Comma-separated ids to clear the default flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_default: Vec<TrackRef>,

    /// Comma-separated ids to set the forced-display flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    forced: Vec<TrackRef>,

    /// Comma-separated ids to clear the forced-display flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_forced: Vec<TrackRef>,

    /// Comma-separated ids to set the SDH (hearing impaired) flag on
    #[arg(
        long,
        visible_alias = "hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS"
    )]
    sdh: Vec<TrackRef>,

    /// Comma-separated ids to clear the SDH (hearing impaired) flag on
    #[arg(
        long,
        visible_alias = "no-hearing-impaired",
        value_delimiter = ',',
        value_name = "IDS"
    )]
    no_sdh: Vec<TrackRef>,

    /// Comma-separated ids to set the visual impaired flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    visual_impaired: Vec<TrackRef>,

    /// Comma-separated ids to clear the visual impaired flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_visual_impaired: Vec<TrackRef>,

    /// Comma-separated ids to set the commentary flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    commentary: Vec<TrackRef>,

    /// Comma-separated ids to clear the commentary flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_commentary: Vec<TrackRef>,

    /// Comma-separated ids to set the original flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    original: Vec<TrackRef>,

    /// Comma-separated ids to clear the original flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_original: Vec<TrackRef>,

    /// Comma-separated ids to set the text descriptions flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    text_descriptions: Vec<TrackRef>,

    /// Comma-separated ids to clear the text descriptions flag on
    #[arg(long, value_delimiter = ',', value_name = "IDS")]
    no_text_descriptions: Vec<TrackRef>,

    /// Set a track's language, e.g. `--language 1:en`, or `A0:en` for an
    /// added file's track (repeatable)
    #[arg(long = "language", value_parser = parse_ref_value, value_name = "ID:LANG")]
    languages: Vec<(TrackRef, String)>,

    /// Rename a track, e.g. `--name "1:Main Audio"` or `--name A0:English`;
    /// an empty name (`--name 1:`) removes it (repeatable)
    #[arg(long = "name", value_parser = parse_ref_value, value_name = "ID:NAME")]
    names: Vec<(TrackRef, String)>,

    /// Set the container title; an empty string removes it
    #[arg(long)]
    title: Option<String>,

    /// Drop all chapters
    #[arg(long, conflicts_with = "chapters")]
    no_chapters: bool,

    /// Take the output's chapters from a chapter file, in place of the
    /// input's: Matroska chapter XML, or a text of `CHAPTER01=00:00:00.000`
    /// and `CHAPTER01NAME=A name` lines
    #[arg(long, value_name = "FILE")]
    chapters: Option<PathBuf>,

    /// Write a chapter every so many minutes from the start, in place of
    /// the input's chapters, named `Chapter 01`, `Chapter 02` and so on
    #[arg(
        long,
        value_name = "MINUTES",
        conflicts_with_all = ["no_chapters", "chapters"]
    )]
    generate_chapters: Option<NonZeroU32>,

    /// Give the chapters new names: `numbered` names them `Chapter 01`,
    /// `Chapter 02` and so on, and `none` takes their names away. The
    /// chapters are the input's, or those of `--generate-chapters`
    #[arg(
        long,
        value_enum,
        value_name = "NAMES",
        conflicts_with_all = ["no_chapters", "chapters"]
    )]
    chapter_names: Option<NewChapterNames>,

    /// Drop all attachments
    #[arg(long)]
    no_attachments: bool,

    /// Comma-separated attachment ids to drop, as `probe` lists them
    /// after the tracks; e.g. `--drop-attachment 1`
    #[arg(
        long = "drop-attachment",
        value_delimiter = ',',
        value_name = "IDS",
        value_parser = parse_attachment_id
    )]
    drop_attachments: Vec<u64>,

    /// Attach a file under its own name, fonts mostly (repeatable)
    #[arg(long, value_name = "FILE")]
    attach: Vec<PathBuf>,

    /// Attach a JPEG or PNG as cover art, stored as `cover.*` or
    /// `cover_land.*` by its orientation so players show it (repeatable)
    #[arg(long, value_name = "FILE")]
    cover: Vec<PathBuf>,

    #[command(flatten)]
    dolby_vision: DolbyVisionOpts,

    #[command(flatten)]
    encode: EncodeOpts,

    /// Shift an audio or subtitle track by SHIFT milliseconds, negative to
    /// start earlier. A subtitle also takes a STRETCH, which multiplies
    /// its timestamps first, for a drift: `25/23.976` fits a 25 fps
    /// subtitle to a 23.976 fps video (repeatable)
    #[arg(
        long = "sync",
        value_parser = parse_sync,
        value_name = "ID:SHIFT[,STRETCH]",
        conflicts_with = "in_place"
    )]
    sync: Vec<(TrackRef, TrackSync)>,

    /// Also write a track to a file of its own, as `ID` or `ID:PATH`; without
    /// a path it is named after its source, beside the input (repeatable).
    #[arg(long = "extract", value_parser = parse_extract_item, value_name = "ID[:PATH]")]
    extract: Vec<ExtractItem>,

    /// Also write an input attachment to a file of its own, as `ID` or
    /// `ID:PATH`; without a path it keeps its own name, beside the input
    /// (repeatable)
    #[arg(long = "extract-attachment", value_parser = parse_attachment_item, value_name = "ID[:PATH]")]
    extract_attachments: Vec<ExtractItem>,

    /// Also write a video track's RPUs to a file, as the output carries
    /// them, as `ID` or `ID:PATH`; without a path it is `<input>.rpu.bin`
    /// beside the input (repeatable)
    #[arg(long = "extract-rpu", value_parser = parse_rpu_item, value_name = "ID[:PATH]")]
    extract_rpus: Vec<ExtractItem>,

    /// Also write a video track's HDR10+ metadata to a JSON, as the output
    /// carries it, as `ID` or `ID:PATH`; without a path it is
    /// `<input>.hdr10plus.json` beside the input (repeatable)
    #[arg(long = "extract-hdr10plus", value_parser = parse_hdr10plus_item, value_name = "ID[:PATH]")]
    extract_hdr10plus: Vec<ExtractItem>,

    /// Also write the chapters the output holds to a chapter file, as
    /// `--extract-chapters` or `--extract-chapters=PATH`; without a path it
    /// is `<input>.chapters.xml` beside the input. A path that ends in
    /// `.xml` takes Matroska chapter XML, and any other a text of
    /// `CHAPTER01=00:00:00.000` and `CHAPTER01NAME=A name` lines
    #[arg(
        long = "extract-chapters",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true
    )]
    extract_chapters: Option<Option<PathBuf>>,

    /// Where the extractions named after their source go
    #[arg(long, value_name = "DIR")]
    extract_dir: Option<PathBuf>,

    /// Replace the output file and any extraction that already exists
    #[arg(long)]
    overwrite: bool,

    /// Apply the edits to the source file itself instead of writing a new
    /// file; metadata edits only (no drops or reorders)
    #[arg(long)]
    in_place: bool,

    /// Print the plan without running it
    #[arg(long)]
    dry_run: bool,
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
    /// Tracks to write, as `ID` or `ID:PATH`; `--kind`, `--attachment`,
    /// `--extract-rpu`, `--extract-hdr10plus`, `--extract-chapters`,
    /// `--encode` or a conversion CLI option may stand in for the list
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

    /// Every extractable track of a class, named after the input (repeatable)
    #[arg(long, value_enum, value_name = "KIND")]
    kind: Vec<Kind>,

    /// Attachments to write, as `ID` or `ID:PATH`; without a path the
    /// file keeps its own name (repeatable)
    #[arg(long = "attachment", value_parser = parse_attachment_item, value_name = "ID[:PATH]")]
    attachments: Vec<ExtractItem>,

    /// A video track's RPUs, as the conversion leaves them, as `ID` or
    /// `ID:PATH`; without a path the file is `<input>.rpu.bin` (repeatable)
    #[arg(long = "extract-rpu", value_parser = parse_rpu_item, value_name = "ID[:PATH]")]
    extract_rpus: Vec<ExtractItem>,

    /// A video track's HDR10+ metadata, as the conversion leaves it, as
    /// `ID` or `ID:PATH`; without a path the file is
    /// `<input>.hdr10plus.json` (repeatable)
    #[arg(long = "extract-hdr10plus", value_parser = parse_hdr10plus_item, value_name = "ID[:PATH]")]
    extract_hdr10plus: Vec<ExtractItem>,

    /// The chapters, to a chapter file, as `--extract-chapters` or
    /// `--extract-chapters=PATH`; without a path the file is
    /// `<input>.chapters.xml`. A path that ends in `.xml` takes Matroska
    /// chapter XML, and any other a text of `CHAPTER01=00:00:00.000` and
    /// `CHAPTER01NAME=A name` lines
    #[arg(
        long = "extract-chapters",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true
    )]
    extract_chapters: Option<Option<PathBuf>>,

    /// A conversion CLI option writes the converted stream, so its track
    /// need not be listed. When the track's metadata files carry every
    /// option, only those files are written: the RPUs carry the Dolby Vision
    /// options, the HDR10+ metadata the HDR10+ ones. Listing the track writes
    /// the stream as well
    #[command(flatten)]
    dolby_vision: DolbyVisionOpts,

    /// An `--encode` writes the encoded track, so its track need not be
    /// listed
    #[command(flatten)]
    encode: EncodeOpts,

    /// Where the files named after the input go (default: beside it)
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,

    /// Replace files that already exist
    #[arg(long)]
    overwrite: bool,

    /// Print the plan without running it
    #[arg(long)]
    dry_run: bool,
}

/// A track or attachment and where it goes; `None` = the derived name
type ExtractItem = (ExtractRef, Option<PathBuf>);

/// The CLI options of the one pass over a video track's stream: where the RPUs
/// come from, the Dolby Vision target, the RPU edits, and the HDR10+ drop
/// or replacement
#[derive(Debug, Default, clap::Args)]
struct DolbyVisionOpts {
    /// Convert a Dolby Vision track, as `ID:TARGET`. A track written as
    /// HEVC takes `8.1` (profile 7 to 8.1, the enhancement layer dropped),
    /// `8.1-mapped` (8.1 with the mapping kept), `mel` (FEL to MEL), `8.4`
    /// (an HLG base layer) or `none` (Dolby Vision removed). A track written
    /// as AV1 takes `10.1`, `10.1-mapped`, `10.4` or `none`. A target names
    /// the profile the track comes out as, so `10.1` keeps the RPUs of a
    /// P8.1 track. A P5 or P10.0 track converts into an RPU file alone,
    /// written without the track. The edits below need no target; without
    /// one the RPUs keep their profile (repeatable)
    #[arg(long = "dolby-vision", value_parser = parse_dolby_vision, value_name = "ID:TARGET")]
    dolby_vision: Vec<(TrackRef, DvTargetName)>,

    /// Take a track's RPUs from a file, one per frame in display order.
    /// The track's own RPUs and enhancement layer are dropped (repeatable)
    #[arg(long = "dv-rpu", value_parser = parse_ref_path, value_name = "ID:PATH")]
    dv_rpu: Vec<(TrackRef, PathBuf)>,

    /// Generate Dolby Vision from HDR10+ metadata, one shot per scene: the
    /// track's own, or the JSON at PATH (repeatable)
    #[arg(long = "dv-generate", value_parser = parse_optional_path, value_name = "ID[:PATH]")]
    dv_generate: Vec<(TrackRef, Option<PathBuf>)>,

    /// Generate Dolby Vision from HDR10+ measured from the track's decoded
    /// picture, one shot per measured scene. Decoding the track with ffmpeg
    /// takes a while (repeatable)
    #[arg(long = "dv-generate-measured", value_name = "ID")]
    dv_generate_measured: Vec<TrackRef>,

    /// What gives a generated shot its peak: an HDR10+ value (`histogram`,
    /// `histogram99`, `max-scl` or `max-scl-luminance`) or the measured
    /// `brightest-block`. It needs `--dv-generate` or
    /// `--dv-generate-measured` on the track. `brightest-block` needs
    /// `--dv-generate-measured`. The default is `histogram`, and
    /// `brightest-block` with `--dv-generate-measured` (repeatable)
    #[arg(long = "dv-peak", value_parser = parse_peak, value_name = "ID:SOURCE")]
    dv_peak: Vec<(TrackRef, PeakSource)>,

    /// Zero the active area offsets of a Dolby Vision track, for a picture
    /// cropped to fill the frame (repeatable)
    #[arg(long = "dv-crop", value_name = "ID")]
    dv_crop: Vec<TrackRef>,

    /// Set the active area offsets of a Dolby Vision track, in pixels
    /// (repeatable)
    #[arg(long = "dv-active-area", value_parser = parse_active_area, value_name = "ID:LEFT,RIGHT,TOP,BOTTOM")]
    dv_active_area: Vec<(TrackRef, [u16; 4])>,

    /// Set the L6 fallback values of a Dolby Vision track: the mastering
    /// display's maximum and minimum, MaxCLL and MaxFALL (repeatable)
    #[arg(long = "dv-level6", value_parser = parse_level6, value_name = "ID:MAXDML,MINDML,MAXCLL,MAXFALL")]
    dv_level6: Vec<(TrackRef, Level6)>,

    /// Remove the CM v4.0 metadata of a Dolby Vision track, leaving
    /// CM v2.9 (repeatable)
    #[arg(long = "dv-cm29", value_name = "ID")]
    dv_cm29: Vec<TrackRef>,

    /// Drop the HDR10+ metadata of a video track (repeatable)
    #[arg(long = "drop-hdr10plus", value_name = "ID")]
    drop_hdr10plus: Vec<TrackRef>,

    /// Take a video track's HDR10+ metadata from a JSON, one entry per
    /// frame in display order. The track's own is removed (repeatable)
    #[arg(long = "hdr10plus-json", value_parser = parse_ref_path, value_name = "ID:PATH")]
    hdr10plus_json: Vec<(TrackRef, PathBuf)>,

    /// Measure a video track's HDR10+ metadata from its decoded picture,
    /// one scene per shot found in the picture. The track's own is removed.
    /// Decoding the track with ffmpeg takes a while (repeatable)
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
struct EncodeOpts {
    /// Encode an audio track to a codec at a bitrate, or a video track to
    /// a codec at a quality (repeatable)
    ///
    /// An audio track takes `ID:CODEC` or `ID:CODEC,KBPS`. The audio
    /// codecs are `flac`, `opus`, `aac`, `eac3` and `ac3`. Every one but
    /// `flac` needs a bitrate in kbps: `--encode 1:opus,256`. A derived id
    /// adds the encode as a new track and leaves its source track as it
    /// is: `--encode 1.1:ac3,640`.
    ///
    /// A video track takes `ID:CODEC,QUALITY` or `ID:CODEC,QUALITY,PRESET`.
    /// The video codecs are `hevc` and `av1`. On the CPU, x265 encodes HEVC
    /// and SVT-AV1 encodes AV1. `--encoder` picks a GPU encoder. A GPU
    /// encoder encodes HEVC, and AV1 where `devices` lists it. QUALITY is
    /// the encoder's own setting. It is x265's and SVT-AV1's CRF, NVENC's
    /// CQ, AMF's and Vulkan's QP, Quick Sync's ICQ, and VideoToolbox's
    /// quality. VA-API takes an ICQ on an Intel GPU and a QP on an AMD GPU.
    /// SVT-AV1's CRF and NVENC's CQ for AV1 go up to 63, VideoToolbox's
    /// quality up to 100, and every other setting up to 51. A lower number
    /// keeps more of the picture and makes a larger file. With VideoToolbox
    /// a higher number keeps more of the picture. The preset is one of
    /// x265's names, an SVT-AV1 number from 0 to 13, or NVENC's `p1` to
    /// `p7`: `--encode 0:hevc,18,slow`, `--encode 0:av1,28,6`. Without a
    /// preset, x265 encodes at `slow`, SVT-AV1 at 4 and NVENC at `p7`.
    /// The other GPU encoders take no preset. A video track whose
    /// `--encoder-params` or `--encoder-set` gives the encoder its
    /// parameters takes `ID:CODEC` alone.
    #[arg(long = "encode", value_parser = parse_encode, value_name = "ID:CODEC[,KBPS|,QUALITY[,PRESET]]")]
    encode: Vec<(TrackRef, Encode)>,

    /// The encoder of a video track's `--encode`, as `ID:ENCODER`: `--encode
    /// 0:hevc,22 --encoder 0:nvenc`. The encoders are `cpu`, `nvenc`, `amf`,
    /// `vulkan`, `vaapi`, `qsv` and `videotoolbox`. Without `--encoder` a
    /// track encodes on the CPU. The `devices` command lists the encoders
    /// this machine has (repeatable)
    #[arg(long = "encoder", value_parser = parse_encoder, value_name = "ID:ENCODER")]
    encoder: Vec<(TrackRef, VideoEncoder)>,

    /// SVT-AV1's level of parallelism for a track's `--encode` to AV1 on the
    /// CPU, as `ID:LEVEL` from 1 to 6: `--encode 0:av1,25,4 --parallelism
    /// 0:2`. A lower level takes less memory and encodes slower. The stream
    /// is the same at every level. Without `--parallelism`, SVT-AV1 picks a
    /// level from the CPU's threads (repeatable)
    #[arg(long = "parallelism", value_parser = parse_parallelism, value_name = "ID:LEVEL")]
    parallelism: Vec<(TrackRef, u8)>,

    /// Every parameter the encoder of a video track's `--encode` is given,
    /// as `ID:LINE` (repeatable)
    ///
    /// The line holds the quality and the preset too. So the track's
    /// `--encode` names the codec alone, and the track takes no
    /// `--parallelism`: `--encode 0:hevc --encoder-params "0:--preset slower
    /// --crf 17 --no-sao"`. x265 and SVT-AV1 take the options of their own
    /// programs, or their parameters as `name=value` joined by colons:
    /// `--encoder-params 0:preset=slower:crf=17:no-sao`. A GPU encoder takes
    /// ffmpeg's options: `--encoder-params "0:-preset p7 -rc vbr -cq 22"`.
    /// The `parameters` command lists what each encoder takes.
    ///
    /// remuxkit sets the picture's size, its frame rate, its colour and its
    /// HDR metadata itself, and refuses a line that sets one of them. Before
    /// the job starts, the encoder is opened with the line and encodes two
    /// frames. A line it refuses, or a parameter of the line it would run
    /// without, stops the job there. What the line does to the picture is
    /// yours to judge.
    #[arg(long = "encoder-params", value_parser = parse_ref_value, value_name = "ID:LINE")]
    encoder_params: Vec<(TrackRef, String)>,

    /// A saved set of parameters for the encoder of a video track's
    /// `--encode`, as `ID:NAME` (repeatable)
    ///
    /// The set stands in for the line of `--encoder-params`. So the
    /// track's `--encode` names the codec alone: `--encode 0:hevc
    /// --encoder-set 0:film`. It is one of the sets of the track's encoder.
    /// `encoder-sets save` saves a set, and `encoder-sets` lists them.
    #[arg(long = "encoder-set", value_parser = parse_ref_value, value_name = "ID:NAME")]
    encoder_set: Vec<(TrackRef, String)>,

    /// The saved sets, read from the store for a job with an
    /// `--encoder-set`
    #[arg(skip)]
    saved_sets: SavedSets,

    /// Mix an encoded audio track down to stereo or to 5.1, as `ID:2.0`
    /// or `ID:5.1` (repeatable)
    #[arg(long = "downmix", value_parser = parse_downmix, value_name = "ID:LAYOUT")]
    downmix: Vec<(TrackRef, Downmix)>,

    /// Cut columns and rows off the picture of an encoded video track, in
    /// pixels. Each number must be even. `ID:detect` finds the black bars
    /// of the picture first, and prints the crop that cuts them off
    /// (repeatable)
    #[arg(long = "crop", value_parser = parse_crop, value_name = "ID:LEFT,RIGHT,TOP,BOTTOM|ID:detect")]
    crop: Vec<(TrackRef, Crop)>,

    /// Scale the picture of an encoded video track down until it fits in
    /// WIDTH by HEIGHT pixels. The picture keeps its shape. `1080p`
    /// stands for 1920x1080 and `720p` for 1280x720 (repeatable)
    #[arg(long = "scale", value_parser = parse_scale, value_name = "ID:WIDTHxHEIGHT")]
    scale: Vec<(TrackRef, ScaleToFit)>,

    /// What the encode of a profile 7 FEL track starts from, as
    /// `ID:composed` or `ID:base-layer`. `composed` bakes the picture the
    /// two layers compose into one layer. `base-layer` encodes the base
    /// layer alone. Without `--fel`, an encode bakes a FEL that makes the
    /// picture brighter than its base layer. A bake of a track with HDR10+
    /// of its own measures new HDR10+ from the composed picture.
    /// `--drop-hdr10plus` and `--hdr10plus-json` take the place of that
    /// measurement. Composing every frame takes a while (repeatable)
    #[arg(long = "fel", value_parser = parse_fel, value_name = "ID:composed|ID:base-layer")]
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

const REMUX_EXAMPLES: &str = "Examples:
  Keep video, the first audio track, and English subtitles; make that
  audio the default:
      remuxkit-cli remux in.mkv -o out.mkv --keep 0,1,4 --default 1

  Rename and re-tag a track (ids come from `remuxkit-cli probe in.mkv`):
      remuxkit-cli remux in.mkv -o out.mkv --language 1:en --name \"1:Main Audio\"

  Retitle the file and drop its attachments:
      remuxkit-cli remux in.mkv -o out.mkv --title \"The Green Mile (1999)\" --no-attachments

  Add a subtitle file, tagged English and made the default of its class:
      remuxkit-cli remux in.mkv -o out.mkv --add subs.srt --language A0:en --default A0

  Build a container from bare streams:
      remuxkit-cli remux video.hevc -o out.mkv --add audio.ac3 --add subs.srt

  Fix metadata on the file itself, instantly and without writing a copy:
      remuxkit-cli remux in.mkv --in-place --title \"Better Title\" --default 2

  Swap the cover art the same way (attachment ids come from `probe` too):
      remuxkit-cli remux in.mkv --in-place --drop-attachment 1 --cover art.png

  Leave the commentary out of the copy but keep it as a file beside the input:
      remuxkit-cli remux in.mkv -o out.mkv --keep 0,1,2,4 --extract 3

  Rename a chapter: write the list as text, edit that file, and give it back:
      remuxkit-cli extract in.mkv --extract-chapters=chapters.txt
      remuxkit-cli remux in.mkv --in-place --chapters chapters.txt

  Give a film without chapters one every ten minutes:
      remuxkit-cli remux in.mkv --in-place --generate-chapters 10

  Convert the Dolby Vision video from profile 7 to 8.1, which more players support:
      remuxkit-cli remux in.mkv -o out.mkv --dolby-vision 0:8.1

  Keep the Dolby Vision but zero its letterbox offsets:
      remuxkit-cli remux in.mkv -o out.mkv --dv-crop 0

  Make Dolby Vision from the video's HDR10+ metadata:
      remuxkit-cli remux in.mkv -o out.mkv --dv-generate 0

  Encode the first audio track to FLAC and the second to Opus at 256 kbps:
      remuxkit-cli remux in.mkv -o out.mkv --encode 1:flac --encode 2:opus,256

  Keep the first audio track and add a named AC-3 made from it:
      remuxkit-cli remux in.mkv -o out.mkv --encode 1.1:ac3,640 --name \"1.1:AC-3 5.1\"

  Encode the video to HEVC, cut off its black bars and scale it down to 1080p:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc,18,slow --crop 0:0,0,276,276 --scale 0:1080p

  Encode the video to AV1 on Quick Sync, where `devices` lists its AV1:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:av1,17 --encoder 0:qsv

  Encode a profile 7 video with its FEL baked in, as profile 8.1:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc,18,slow --fel 0:composed --dolby-vision 0:8.1

  Encode a Dolby Vision video to AV1, as profile 10.1:
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:av1,28 --dolby-vision 0:10.1

  Encode the video with x265 on parameters of your own (`remuxkit-cli parameters hevc` lists them):
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc --encoder-params \"0:--preset slower --crf 17 --no-sao\"";

const EXTRACT_EXAMPLES: &str = "Examples:
  Write the English SDH subtitles beside the input, as in.en.sdh.sup:
      remuxkit-cli extract in.mkv 4

  Name the files yourself:
      remuxkit-cli extract in.mkv 1:audio.thd 4:subs.sup

  Every subtitle track, into a folder:
      remuxkit-cli extract in.mkv --kind subtitle --dir subs

  The chapters, as in.chapters.xml beside the input:
      remuxkit-cli extract in.mkv --extract-chapters

  The video converted to Dolby Vision profile 8.1, as a bare stream beside the input:
      remuxkit-cli extract in.mkv --dolby-vision 0:8.1

  The video's RPUs converted to profile 8.1, as in.rpu.bin, without the stream:
      remuxkit-cli extract in.mkv --dolby-vision 0:8.1 --extract-rpu 0

  The first audio track as stereo AAC at 192 kbps, as in.en.aac beside the input:
      remuxkit-cli extract in.mkv --encode 1:aac,192 --downmix 1:2.0

  The video encoded to AV1, as an IVF file beside the input:
      remuxkit-cli extract in.mkv --encode 0:av1,28";

const ENCODER_SETS_EXAMPLES: &str = "Examples:
  Save a line for x265 as the set `film`, and encode a video with it:
      remuxkit-cli encoder-sets save film hevc \"--preset slower --crf 17 --no-sao\"
      remuxkit-cli remux in.mkv -o out.mkv --encode 0:hevc --encoder-set 0:film

  Save a set for NVENC's AV1 encoder, over the one of that name:
      remuxkit-cli encoder-sets save fast av1 \"-preset p4 -cq 30\" --encoder nvenc --replace

  List the sets, and remove one:
      remuxkit-cli encoder-sets
      remuxkit-cli encoder-sets remove film hevc";

const PARAMETERS_EXAMPLES: &str = "Examples:
  Every parameter of x265:
      remuxkit-cli parameters hevc

  SVT-AV1's parameters that have to do with film grain:
      remuxkit-cli parameters av1 grain

  NVENC's HEVC parameters, as JSON:
      remuxkit-cli parameters hevc --encoder nvenc --json";

/// "cpu" or "CPU" -> Cpu, "RTX" -> Gpu("RTX"). macOS refuses a GPU's
/// name, since VideoToolbox picks the GPU there
fn parse_decode_on(s: &str) -> Result<DecodeOn, String> {
    if s.eq_ignore_ascii_case("cpu") {
        return Ok(DecodeOn::Cpu);
    }
    if cfg!(target_os = "macos") {
        return Err(format!(
            "`{s}` is not `cpu`; VideoToolbox picks the GPU on macOS"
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
        return Err(format!("`{s}` is a list; give each id on its own"));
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
                "`{other}` is not a Dolby Vision target; an HEVC output takes {}, and an AV1 output {}",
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
                "`{name}` is not a peak source; the sources are histogram, histogram99, max-scl, max-scl-luminance and brightest-block"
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
                "track {id} is derived, and only an audio encode adds a track"
            ));
        }

        return Ok((id, Encode::Video(parse_video_encode(codec, &settings)?)));
    }

    let codec = AudioCodec::ALL
        .into_iter()
        .find(|codec| codec.probe_name() == name)
        .ok_or_else(|| {
            format!(
                "`{name}` is not a codec to encode to; the audio codecs are flac, opus, aac, eac3 and ac3, and the video codecs are hevc and av1"
            )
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
                EncoderSettings::Expert(EncoderParameters::default()),
            ));
        }
        [quality] => (*quality, None),
        [quality, preset] => (*quality, Some(*preset)),
        _ => {
            let name = codec.probe_name();
            return Err(format!(
                "`{name}` takes a quality and an optional preset, as ID:{name},QUALITY or ID:{name},QUALITY,PRESET"
            ));
        }
    };
    let quality = quality
        .parse::<u8>()
        .map_err(|_| match quality.parse::<u64>() {
            Ok(_) => format!("`{quality}` is past every encoder's quality scale"),
            Err(_) => format!("`{quality}` is not a quality; a quality is a whole number"),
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
                "`{s}` is not a preset; x265's presets are ultrafast, superfast, veryfast, faster, fast, medium, slow, slower, veryslow and placebo, SVT-AV1's are 0 to 13, and NVENC's are p1 to p7"
            )
        })
}

/// "hevc" -> HEVC, by ffprobe's name of the codec
fn parse_video_codec(s: &str) -> Result<VideoCodec, String> {
    (VideoCodec::ALL.into_iter())
        .find(|codec| codec.probe_name() == s)
        .ok_or_else(|| format!("`{s}` is not a video codec; the video codecs are hevc and av1"))
}

/// "nvenc" -> NVENC, by `VideoEncoder::name`
fn parse_encoder_name(s: &str) -> Result<VideoEncoder, String> {
    (VideoEncoder::ALL.into_iter())
        .find(|encoder| encoder.name() == s)
        .ok_or_else(|| {
            format!(
                "`{s}` is not an encoder; the encoders are cpu, nvenc, amf, vulkan, vaapi, qsv and videotoolbox"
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
            format!("`{level}` is not a level of parallelism; SVT-AV1's go from {first} to {last}")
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
            "{} does not run on this platform; the encoders here are {listed}",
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
        VideoEncoder::Cpu => return Err("the CPU encodes on no GPU".to_owned()),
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
        .ok_or_else(|| format!("`{layout}` is not a downmix; the downmixes are 2.0 and 5.1"))?;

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
            tools,
            color,
            json,
            details,
        } => {
            apply_color(color);
            let tools = tools.verified().await?;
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
            let tools = tools.verified().await?;
            commands::remux::run(&tools, path, output, *opts).await?;
        }
        Cli::Extract {
            path,
            opts,
            tools,
            color,
        } => {
            apply_color(color);
            let tools = tools.verified().await?;
            commands::extract::run(&tools, path, opts).await?;
        }
        Cli::Devices { tools, color } => {
            apply_color(color);
            let tools = tools.verified().await?;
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
                "`mp3` is not a codec to encode to; the audio codecs are flac, opus, aac, eac3 and ac3, and the video codecs are hevc and av1"
                    .to_owned()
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
            settings: EncoderSettings::Expert(EncoderParameters::default()),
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
            Err(
                "`hevc` takes a quality and an optional preset, as ID:hevc,QUALITY or ID:hevc,QUALITY,PRESET"
                    .to_owned()
            )
        );
        assert_eq!(
            parse_encode("0:hevc,high"),
            Err("`high` is not a quality; a quality is a whole number".to_owned())
        );
        assert_eq!(
            parse_encode("0:hevc,300"),
            Err("`300` is past every encoder's quality scale".to_owned())
        );
        assert_eq!(
            parse_encode("0:hevc,18,snail"),
            Err(
                "`snail` is not a preset; x265's presets are ultrafast, superfast, veryfast, faster, fast, medium, slow, slower, veryslow and placebo, SVT-AV1's are 0 to 13, and NVENC's are p1 to p7"
                    .to_owned()
            )
        );
        assert_eq!(
            parse_encode("0.1:hevc,18"),
            Err("track 0.1 is derived, and only an audio encode adds a track".to_owned())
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
                "`NVENC` is not an encoder; the encoders are cpu, nvenc, amf, vulkan, vaapi, qsv and videotoolbox"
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
            Err("the CPU encodes on no GPU".to_owned())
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
            Err("`7.1` is not a downmix; the downmixes are 2.0 and 5.1".to_owned())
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
            Err("`7` is not a level of parallelism; SVT-AV1's go from 1 to 6".to_owned())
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
            "{} does not run on this platform",
            elsewhere.label()
        )));
        assert!(parse_encoder("0:cpu").is_ok());
    }

    #[test]
    fn a_later_encode_gpu_of_an_encoder_replaces_an_earlier_one() {
        if cfg!(target_os = "macos") {
            return;
        }

        let args = [
            "remuxkit-cli",
            "devices",
            "--encode-gpu",
            "nvenc:first",
            "--encode-gpu",
            "amf:Radeon",
            "--encode-gpu",
            "nvenc:second",
        ];
        let Ok(Cli::Devices { tools, .. }) = Cli::try_parse_from(args) else {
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
