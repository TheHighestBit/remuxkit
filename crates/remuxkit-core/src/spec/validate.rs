use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::transform::{
    KeptRpus, carries_rpu_or_hdr10plus, file_targets, foreign_rpus_over_ipt_picture, gains_record,
    has_hdr10plus, ipt_picture, is_bt2020_matrix, is_hlg, is_interlaced, is_pq, is_wide_gamut,
    kept_rpus, mp4_carry_refusal, output_codec, starting_rpu, targets, unread_hdr10plus_version,
    webm_rules_out, webm_rules_out_copy,
};
use super::validate_video_encode::{mixed_gpu_encoders, video_encode_blockers};
use super::{
    ActiveArea, AttachmentSelection, AudioCodec, AudioEncode, AudioIntents, Destination,
    DolbyVision, Downmix, DvTarget, ExtractRef, Hdr10Plus, HdrMetadataFiles, Intents,
    ListedChapters, Preset, Rates, Rational, RemuxSpec, RpuSource, SVT_AV1_PARALLELISM, Takes,
    TrackRef, TrackSelection, TrackSync, TrackTransform, VideoCodec, VideoEncoder,
    carries_hdr10plus, carries_rpu, container_refuses_encode, default_layout, same_path,
    wants_webm,
};
use muxkit::encoding::unread_encoding;

use crate::changes::{Change, changes};
use crate::chapter_file::ChapterFileFormat;
use crate::dovi;
use crate::encoder_parameters::{ParameterProblem, ParameterTable, table_of};
use crate::languages::{LanguageTag, TagError};
use crate::ops::piped_subtitles::irregular_text_lines;
use crate::ops::{self, FileRefusal, NewFileWriter, NotForTheMuxer, TrackRefusal};
use crate::plan::PlanContext;
use crate::probe::{
    AudioTrack, ContainerInfo, DvProfile, HdrFormat, HdrMetadataFile, IrregularTextLine, LeftOut,
    MediaInfo, Mp4Answer, Mp4Feature, Mp4Refusal, RpuInfo, TrackCommon, TrackKind, VideoTrack,
    pix_fmt_bit_depth,
};

/// The largest file an attachment takes. ffmpeg reads a larger binary
/// element as damaged, and then finds the output's tracks twice
/// (`libavformat/matroskadec.c:1271`)
const MAX_ATTACHED_FILE: u64 = 256 << 20;

/// A problem with a [`RemuxSpec`]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize)]
pub enum SpecError {
    #[error("track {track} does not exist in its source")]
    UnknownTrack { track: TrackRef },

    #[error(
        "track {track}: there is no added file {}",
        TrackRef::source_label(track.source)
    )]
    UnknownSource { track: TrackRef },

    #[error("track {track} is not part of the selection")]
    NotSelected { track: TrackRef },

    #[error("track {track} is selected more than once")]
    DuplicateTrack { track: TrackRef },

    #[error("track {track}: `{tag}` is not a language tag: {reason}")]
    InvalidLanguage {
        track: TrackRef,
        tag: String,
        reason: TagError,
    },

    #[error(
        "track {track} was selected as {spec}, but the source has {probed}; \
         the file has changed since it was probed"
    )]
    KindMismatch {
        track: TrackRef,
        spec: TrackKind,
        probed: TrackKind,
    },

    #[error(
        "track {track} was selected with UID {spec}, but the source has UID {probed}; \
         the file has changed since it was probed"
    )]
    UidMismatch {
        track: TrackRef,
        spec: u64,
        probed: u64,
    },

    #[error("no tracks selected")]
    NoTracksSelected,

    #[error("attachment {id} does not exist in the input")]
    UnknownAttachment { id: u64 },

    #[error("attachment {id} is listed more than once")]
    DuplicateAttachment { id: u64 },

    #[error("the chapter with UID {uid} does not exist in the input")]
    UnknownChapter { uid: u64 },

    #[error("the chapter with UID {uid} is listed more than once")]
    DuplicateChapter { uid: u64 },

    /// `row` counts the list's rows from 1
    #[error("chapter {row} of the list starts later than a Matroska file can state")]
    ChapterTooLate { row: usize },

    /// `row` counts the list's rows from 1
    #[error(
        "the name of chapter {row} of the list holds a zero byte, which ends a name in a Matroska file"
    )]
    ChapterNameHoldsZero { row: usize },

    #[error("the chapter file `{}` cannot be used: {reason}", path.display())]
    ChapterFileUnreadable { path: PathBuf, reason: String },

    #[error("`{}` is attached more than once", path.display())]
    DuplicateAttach { path: PathBuf },

    #[error("`{}` cannot be attached: {reason}", path.display())]
    AttachUnreadable { path: PathBuf, reason: &'static str },

    #[error(
        "`{}` is {}, too large to attach: an attached file takes {} at most",
        path.display(),
        crate::probe::display::format_size(*size),
        crate::probe::display::format_size(MAX_ATTACHED_FILE)
    )]
    AttachTooLarge { path: PathBuf, size: u64 },

    /// A file of a job that writes a new file, which remuxkit's muxer reads
    /// nothing of: the input, a file a kept track is of, or a file the mux
    /// would feed an encode from (`ops::mux::file_refusal`)
    #[error("`{}` cannot be remuxed: {refusal}", path.display())]
    FileRefused { path: PathBuf, refusal: FileRefusal },

    /// A kept track that remuxkit's muxer does not take from its file, and
    /// that the output does not leave out (`ops::mux::track_refusal`). An
    /// encoded track and a derived track are refused where the mux cannot
    /// feed their encode
    #[error("track {track} cannot be remuxed: {refusal}. Leave it out to run the job")]
    TrackRefused {
        track: TrackRef,
        refusal: TrackRefusal,
    },

    /// A track the output does not keep, whose sound encode the job
    /// extracts beside a kept encode, and that remuxkit's muxer does not
    /// take from its file
    #[error("track {track} cannot be encoded: {refusal}")]
    EncodeRefused {
        track: TrackRef,
        refusal: TrackRefusal,
    },

    /// A new file whose every kept track the output leaves out
    /// (`ops::mux::left_out_of_the_output`). Such a file holds no track.
    /// `left_out` holds each kept track and why it is left out
    #[error("nothing is left to write: {}", left_out_words(left_out))]
    NothingLeftToWrite { left_out: Vec<(TrackRef, LeftOut)> },

    /// A SubRip file or a script of a kept track, with a line that would
    /// break the track that remuxkit's muxer writes of it
    /// (`IrregularLine::breaks_the_track`). `line` is the first such line
    #[error(
        "`{}` {line}. Repair it in a subtitle editor, or leave it out of the job",
        path.display()
    )]
    BrokenSubtitleText {
        path: PathBuf,
        line: IrregularTextLine,
    },

    #[error("the output path is the input path")]
    OutputIsInput,

    #[error("the output path is an existing directory, not a file")]
    OutputIsDirectory,

    #[error("the output file already exists")]
    OutputExists,

    /// Windows opens `file/` as `file`, so the job would replace it
    #[error("`{}` ends in a separator, so it names a folder, not a file", path.display())]
    PathNamesFolder { path: PathBuf },

    #[error("`{}` is read-only", path.display())]
    ReadOnly { path: PathBuf },

    #[error(
        "the input is the output's temporary staging path; the remux would overwrite its own input"
    )]
    InputIsStaging,

    #[error("in-place editing only works on Matroska files")]
    InPlaceNotMatroska,

    #[error("cannot edit in place: \"{change}\" needs a full remux")]
    InPlaceNeedsRemux { change: String },

    #[error("no changes to apply in place")]
    InPlaceNothingToDo,

    #[error("the spec changes the container, but its destination is untouched")]
    UntouchedWithEdits,

    #[error("nothing to do: the container is untouched and nothing is extracted")]
    UntouchedNothingToDo,

    #[error("{subject} is extracted more than once")]
    DuplicateExtraction { subject: ExtractRef },

    /// A track or an attachment of a file the extraction does not read. A
    /// refused track of an MP4 file takes `ExtractMp4Refused`, and its RPUs
    /// and HDR10+ take `ExtractMetadataMp4Refused`
    #[error("{subject} cannot be extracted: its source is not a Matroska file")]
    ExtractNotMatroska { subject: ExtractRef },

    /// A track of an MP4 file that remuxkit's MP4 reader does not serve
    /// for its extraction
    #[error("track {track} cannot be extracted: {refusal}")]
    ExtractMp4Refused {
        track: TrackRef,
        refusal: Mp4Refusal,
    },

    /// The RPUs or the HDR10+ of a track of an MP4 file that remuxkit's MP4
    /// reader does not serve for the pass
    #[error("{subject} cannot be extracted: {refusal}")]
    ExtractMetadataMp4Refused {
        subject: ExtractRef,
        refusal: Mp4Refusal,
    },

    #[error("track {track} cannot be extracted: remuxkit has no output format for {codec_id}")]
    ExtractUnsupported { track: TrackRef, codec_id: String },

    #[error("track {track} cannot be extracted: remuxkit does not write {format}")]
    ExtractRefused {
        track: TrackRef,
        format: &'static str,
    },

    /// A track whose frames the extraction cannot decode. `reason` says
    /// what the track is: `is encrypted`
    #[error("track {track} cannot be extracted: it {reason}")]
    ExtractEncoded { track: TrackRef, reason: String },

    /// A Matroska track whose entry has no TrackNumber, or one an earlier
    /// entry has
    #[error("track {track} cannot be extracted: its entry has no TrackNumber of its own")]
    ExtractUnnumbered { track: TrackRef },

    #[error("an extraction to `{}` collides with another path of the job", path.display())]
    ExtractPathClash { path: PathBuf },

    #[error("the extraction path `{}` is an existing directory, not a file", path.display())]
    ExtractIsDirectory { path: PathBuf },

    #[error("`{}` already exists", path.display())]
    ExtractExists { path: PathBuf },

    #[error("track {track} is transformed more than once")]
    DuplicateTransform { track: TrackRef },

    #[error("track {track} is transformed, but the transform asks for nothing")]
    TransformEmpty { track: TrackRef },

    #[error("track {track} is not {} {kind} track", if *.kind == TrackKind::Audio { "an" } else { "a" })]
    TransformKind { track: TrackRef, kind: TrackKind },

    #[error(
        "track {track} is transformed, but it is not in the output and no extraction carries its transform"
    )]
    TransformUnused { track: TrackRef },

    /// A track of a file the pass does not read
    #[error(
        "track {track}: Dolby Vision and HDR10+ are changed only in a Matroska file, a bare HEVC stream, an IVF file or an MP4 file"
    )]
    TransformContainerUnread { track: TrackRef },

    /// A track of an MP4 file that the job encodes, and that remuxkit's MP4
    /// reader does not serve for the carry
    #[error(
        "track {track}: its Dolby Vision and HDR10+ cannot be changed across its encode: {refusal}"
    )]
    TransformMp4CarryRefused {
        track: TrackRef,
        refusal: Mp4Refusal,
    },

    /// A track of an MP4 file that remuxkit's MP4 reader does not serve for
    /// the pass
    #[error("track {track}: its Dolby Vision and HDR10+ cannot be changed: {refusal}")]
    TransformMp4Refused {
        track: TrackRef,
        refusal: Mp4Refusal,
    },

    /// An AV1 stream of OBUs has no frame times. mkvmerge counts its frames
    /// at 25 fps
    #[error(
        "track {track} is an AV1 stream of OBUs without frame times, so its Dolby Vision and HDR10+ are read and written only in an IVF file"
    )]
    ObuStreamWithoutTimes { track: TrackRef },

    /// Each layer of a scalable AV1 stream shows a frame of its own. The
    /// pass reads no unit of such a stream
    #[error(
        "track {track} is a scalable AV1 stream, whose Dolby Vision and HDR10+ are neither read nor written"
    )]
    ScalableAv1 { track: TrackRef },

    #[error("track {track} is {found}, not Dolby Vision")]
    NotDolbyVision { track: TrackRef, found: HdrFormat },

    #[error(
        "track {track}: its Dolby Vision cannot {}",
        target_choices(*target, allowed, *codec, *kept)
    )]
    DolbyVisionTargetUnavailable {
        track: TrackRef,
        target: DvTarget,
        /// What it can become
        allowed: Vec<DvTarget>,
        /// The codec of the output's copy of the track, whose names the
        /// targets take
        codec: Option<VideoCodec>,
        /// The RPUs kept, when the output's codec changes their profile
        kept: Option<KeptRpus>,
    },

    /// The track's RPUs are 8.1 already. `kept` is what the output names
    /// them
    #[error(
        "track {track} comes out as Dolby Vision {kept} with its RPUs kept, so it needs no conversion"
    )]
    DolbyVisionAlready81 { track: TrackRef, kept: KeptRpus },

    #[error("track {track} drops its Dolby Vision, so there is nothing to edit")]
    DolbyVisionRemovedExclusive { track: TrackRef },

    #[error("track {track}: the active area offsets leave no picture")]
    ActiveAreaExceedsFrame { track: TrackRef },

    #[error("track {track} is CM v2.9 already")]
    DolbyVisionCmAlready { track: TrackRef },

    #[error("track {track}: Dolby Vision keeps the profile and has no edit, so it changes nothing")]
    DolbyVisionChangesNothing { track: TrackRef },

    #[error("track {track} carries no HDR10+ metadata")]
    NoHdr10Plus { track: TrackRef },

    #[error(
        "track {track} is synced, but nothing carries it: only a remux into a new file applies a sync"
    )]
    SyncNotCarried { track: TrackRef },

    #[error("track {track} stretches by {stretch}, which is not a ratio between 1/10 and 10")]
    SyncStretchInvalid { track: TrackRef, stretch: Rational },

    #[error(
        "track {track}: the shift moves every frame before the start of the file, so none is left"
    )]
    SyncEmptiesTrack { track: TrackRef },

    #[error("track {track}: the shift is longer than a day")]
    SyncShiftTooLong { track: TrackRef },

    #[error("track {track}: the sync is 0 ms with no stretch, so it moves nothing")]
    SyncMovesNothing { track: TrackRef },

    #[error(
        "track {track}: audio can only be shifted; a stretch changes its timestamps but not the speed of its sound"
    )]
    SyncStretchesAudio { track: TrackRef },

    #[error("track {track} declares Dolby Vision, but its frames carry no RPUs to convert")]
    DolbyVisionWithoutRpu { track: TrackRef },

    /// No bitrate given, or 0
    #[error("track {track}: {codec} is lossy, so it needs a bitrate")]
    EncodeNeedsBitrate { track: TrackRef, codec: AudioCodec },

    #[error("track {track}: {codec} is lossless, so it takes no bitrate")]
    EncodeBitrateLossless { track: TrackRef, codec: AudioCodec },

    #[error("track {track}: {codec} is not written at {kbps} kbps, only at {rates}")]
    EncodeBitrate {
        track: TrackRef,
        codec: AudioCodec,
        kbps: u32,
        /// What the encoder writes the track's channels at
        rates: Rates,
    },

    /// An encode of a sound track of a transport or a program stream that
    /// remuxkit's muxer does not feed. It feeds none in a job that writes no
    /// new file. Nor does it feed a track the new file does not keep, where
    /// it does not run the job's encodes. ffmpeg's own read of such a file
    /// times its sound unlike the remux
    #[error("track {track} cannot be encoded: its source is an {format} file")]
    EncodeContainer {
        track: TrackRef,
        /// `MPEG-TS` or `MPEG-PS`
        format: &'static str,
    },

    /// The encoder would move the layout's channels, mix them or refuse
    /// them
    #[error("track {track} is {layout}, which {codec} takes only through a downmix")]
    EncodeLayout {
        track: TrackRef,
        codec: AudioCodec,
        layout: String,
    },

    #[error(
        "track {track} has float samples or more than 24 bits a sample, which FLAC cannot hold whole"
    )]
    EncodeSampleFormat { track: TrackRef },

    #[error(
        "track {track}: a downmix to {downmix} needs more channels than the track's {channels}"
    )]
    DownmixNotFewer {
        track: TrackRef,
        downmix: Downmix,
        channels: u32,
    },

    #[error(
        "track {track} cannot be encoded: a video track is encoded only from a Matroska or an MP4 file"
    )]
    EncodeVideoContainer { track: TrackRef },

    #[error("track {track} is interlaced, and an encode does not deinterlace it")]
    EncodeInterlaced { track: TrackRef },

    /// ffmpeg would turn the picture itself, and the sizes, the crop and
    /// verify count the picture as it is stored
    #[error(
        "track {track} is rotated or flipped by its container, and an encode does not keep that"
    )]
    EncodeTurnedPicture { track: TrackRef },

    /// The encoder would convert the picture, or the picture is not YUV
    #[error(
        "track {track} is {pix_fmt}, a picture {} does not take",
        encoder.codec_encoder_name(*codec)
    )]
    EncodePixelFormat {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        pix_fmt: String,
    },

    /// No GPU encode of a full-range picture was ever run
    #[error(
        "track {track} is full range, a picture {} does not take",
        encoder.codec_encoder_name(*codec)
    )]
    EncodeFullRange {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
    },

    #[error("track {track}: {}", quality_problem(*encoder, *codec, *quality))]
    EncodeQuality {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        quality: u8,
    },

    /// A preset of another encoder, a number outside this encoder's
    /// presets, or a preset for an encoder without presets. `None` is a
    /// missing preset of an encoder with presets
    #[error("track {track}: {}", preset_problem(*encoder, *codec, *preset))]
    EncodePreset {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        preset: Option<Preset>,
    },

    /// A level of parallelism for an encoder that takes none, or a level
    /// outside SVT-AV1's
    #[error("track {track}: {}", parallelism_problem(*encoder, *codec, *level))]
    EncodeParallelism {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        level: u8,
    },

    /// A parameter of an expert setting that the encoder's table does not
    /// take as the setting gives it
    #[error("track {track}: {}", parameter_problem(*encoder, *codec, name, problem))]
    EncoderParameter {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        name: String,
        problem: ParameterProblem,
    },

    /// A line of parameters that does not read, which a front end holds
    /// while it is typed. `problem` says why. validate never gives this,
    /// since a spec holds parameters and no line. The front end adds it to
    /// its plan's errors, so the job waits for a line that reads
    #[error("track {track}: the encoder's parameters do not read: {problem}")]
    EncoderLine { track: TrackRef, problem: String },

    #[error("track {track}: {} does not encode {codec} here", encoder.codec_encoder_name(*codec))]
    EncodeEncoderCodec {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
    },

    /// The video encodes of a job run in one step, whichever files their
    /// tracks are of. The step opens one GPU device, tried for one codec.
    /// `encodes` holds each GPU encode of the job, with its encoder and its
    /// codec
    #[error(
        "{}: a job's GPU encodes take one encoder and one codec",
        gpu_encodes_words(encodes)
    )]
    EncodeEncodersMixed {
        encodes: Vec<(TrackRef, VideoEncoder, VideoCodec)>,
    },

    /// ffmpeg would round an odd offset without a warning
    #[error("track {track}: each crop offset must be an even number")]
    CropNotEven { track: TrackRef },

    #[error("track {track}: the crop offsets leave no picture")]
    CropExceedsFrame { track: TrackRef },

    #[error("track {track}: the picture already fits the size it is scaled down to")]
    ScaleNotSmaller { track: TrackRef },

    #[error(
        "track {track} would be encoded at {width}×{height}, a size {} does not take",
        encoder.codec_encoder_name(*codec)
    )]
    EncodePictureSize {
        track: TrackRef,
        encoder: VideoEncoder,
        codec: VideoCodec,
        width: u32,
        height: u32,
    },

    /// ffmpeg rounds such a crop to whole chroma samples, and the picture
    /// comes out a pixel off
    #[error(
        "track {track} has a container crop of an odd number of pixels, which an encode rounds"
    )]
    EncodeOddContainerCrop { track: TrackRef },

    /// An IVF file has no field for the shape of a pixel, and neither has
    /// the AV1 stream in it
    #[error(
        "track {track} has pixels that are not square, and an extracted AV1 file does not keep their shape"
    )]
    ExtractedAv1PixelShape { track: TrackRef },

    /// An IVF file counts its frames' times in frames of the rate its header
    /// names. mkvmerge reads that rate as the track's frame rate
    #[error(
        "track {track} declares no frame rate, and an extracted AV1 file with its Dolby Vision or HDR10+ counts its frames' times in one"
    )]
    ExtractedAv1FrameRate { track: TrackRef },

    /// A WebM file holds no HEVC. remuxkit's muxer writes WebM for the
    /// output's name
    #[error("track {track} is encoded to HEVC, which a WebM file does not hold")]
    EncodeHevcInWebm { track: TrackRef },

    #[error("track {track} is {codec}, which a WebM file does not hold")]
    NotInWebm { track: TrackRef, codec: String },

    /// WebM has no ContentCompression, and remuxkit undoes zlib and header
    /// stripping alone. `encoding` says what the track is, as
    /// `is compressed with bzlib`
    #[error("track {track} {encoding}, which a WebM file does not hold")]
    CompressedInWebm { track: TrackRef, encoding: String },

    /// The output would carry profile 7 RPUs, and an encode holds the
    /// base layer only. `codec` is the encode's
    #[error(
        "track {track} is encoded, which drops its enhancement layer: convert its Dolby Vision to {} or remove it",
        DvTarget::Profile81.name_in(Some(*codec))
    )]
    EncodeDropsEnhancementLayer { track: TrackRef, codec: VideoCodec },

    /// The bake reads both layers out of the frames of a profile 7 HEVC
    /// track in a Matroska or an MP4 file. A track of an MP4 file that
    /// remuxkit's MP4 reader does not serve for the bake takes
    /// `BakeMp4Refused`. An MP4 track the reader has no facts of takes this
    /// error: a derived track
    #[error(
        "track {track} bakes its FEL, and a bake reads both layers only out of the frames of a profile 7 HEVC track in a Matroska or an MP4 file"
    )]
    BakeWithoutLayers { track: TrackRef },

    /// A bake of a MEL would compose the base layer alone. The track's
    /// first RPU says which layer it holds
    #[error(
        "track {track} bakes its FEL, and its enhancement layer is a MEL, which holds nothing to bake"
    )]
    BakeMel { track: TrackRef },

    /// A track of an MP4 file that the job bakes, and that remuxkit's MP4
    /// reader does not serve for the bake
    #[error("track {track} bakes its FEL, whose layers cannot be read: {refusal}")]
    BakeMp4Refused {
        track: TrackRef,
        refusal: Mp4Refusal,
    },

    /// The bake composes each frame by its own RPU
    #[error(
        "track {track} bakes its FEL, which needs the track's own RPUs, not RPUs from a file or generated ones"
    )]
    BakeForeignRpus { track: TrackRef },

    /// A baked track has one layer. Its picture is already mapped. `codec`
    /// is the encode's
    #[error(
        "track {track} bakes its FEL into one layer: convert its Dolby Vision to {} or remove it",
        DvTarget::Profile81.name_in(Some(*codec))
    )]
    BakeDolbyVisionTarget { track: TrackRef, codec: VideoCodec },

    /// A WebM file holds no Dolby Vision record. Players find Dolby
    /// Vision by its record
    #[error(
        "track {track} goes into a WebM file, which holds no Dolby Vision record: remove its Dolby Vision or write Matroska"
    )]
    DolbyVisionInWebm { track: TrackRef },

    /// HDR10+ in AV1 requires PQ, BT.2020 primaries and the BT.2020 matrix
    /// (HDR10+ AV1 2.2.1)
    #[error(
        "track {track} is written as AV1, which takes HDR10+ only on a PQ picture with BT.2020 primaries and matrix"
    )]
    Av1Hdr10PlusColour { track: TrackRef },

    /// The passes match HDR10+ at version 1 alone
    #[error(
        "track {track} carries HDR10+ at application version {version}, and only version 1 is read"
    )]
    Hdr10PlusVersion { track: TrackRef, version: u8 },

    #[error("track {track} has no encode, so it would only repeat track {}", track.base())]
    DerivedWithoutEncode { track: TrackRef },

    #[error(
        "track {track} is derived from a {kind} track, and only an audio track has derived tracks"
    )]
    DerivedKind { track: TrackRef, kind: TrackKind },

    #[error("track {track} is derived, so it has no UID yet, but its selection names one")]
    DerivedWithUid { track: TrackRef },

    #[error("track {track} declares Dolby Vision, but its RPUs could not be read")]
    DolbyVisionRpuUnread { track: TrackRef },

    #[error("track {track}: `{}` cannot be used: {reason}", path.display())]
    HdrMetadataFileUnreadable {
        track: TrackRef,
        path: PathBuf,
        reason: String,
    },

    #[error("track {track} has {frames} frames, but the RPU file holds {rpus}")]
    RpuFileCount {
        track: TrackRef,
        rpus: u64,
        frames: u64,
    },

    #[error("track {track} has {frames} frames, but the HDR10+ file holds {entries}")]
    Hdr10PlusFileCount {
        track: TrackRef,
        entries: u64,
        frames: u64,
    },

    #[error("track {track}: the RPU file is profile {profile}, which no PQ or HLG picture carries")]
    RpuFileProfile { track: TrackRef, profile: u8 },

    /// RPUs of another profile than 5 written over a P5 or P10.0 picture,
    /// in a stream the job writes. `picture` is the track's profile, and
    /// `rpus` the profile of the RPUs
    #[error(
        "track {track} is Dolby Vision {}: its picture is IPT, which RPUs of profile {rpus} read as YCbCr",
        crate::changes::profile(*picture)
    )]
    IptPictureNeedsProfile5 {
        track: TrackRef,
        picture: DvProfile,
        rpus: u8,
    },

    /// A track of a codec other than HEVC and AV1
    #[error("track {track} is {codec}, not HEVC or AV1, so nothing can be written into its frames")]
    NotHevcOrAv1 { track: TrackRef, codec: String },

    /// ContentEncodings in the track's entry
    #[error(
        "track {track} stores its frames compressed or encrypted, so its HDR metadata cannot be read or written"
    )]
    EncodedFrames { track: TrackRef },

    #[error("track {track} is {found}: Dolby Vision can only be written onto a PQ or HLG picture")]
    DolbyVisionNeedsHdr { track: TrackRef, found: HdrFormat },

    #[error("track {track} is {found}: HDR10+ metadata can only be written onto a PQ picture")]
    Hdr10PlusNeedsPq { track: TrackRef, found: HdrFormat },

    #[error("track {track} carries no HDR10+ metadata to generate Dolby Vision from")]
    NoHdr10PlusToGenerate { track: TrackRef },

    #[error(
        "track {track} has no mastering display luminance, so the generated RPU needs an L6 edit"
    )]
    GeneratedWithoutLevel6 { track: TrackRef },

    #[error("track {track}: a generated RPU needs an L6 mastering display peak above 0 nits")]
    GeneratedLevel6WithoutPeak { track: TrackRef },

    #[error(
        "track {track}: the brightest-block peak needs Dolby Vision generated from a measurement"
    )]
    BrightestBlockWithoutMeasurement { track: TrackRef },

    #[error("track {track} {blocker}")]
    MeasureBlocked {
        track: TrackRef,
        blocker: MeasureBlocker,
    },

    #[error("{subject} cannot be extracted: the track is {codec}, not HEVC or AV1")]
    ExtractNotHevcOrAv1 { subject: ExtractRef, codec: String },

    #[error("{subject} cannot be extracted: the track carries none")]
    NoneToExtract { subject: ExtractRef },

    #[error("{subject} cannot be extracted: the output carries none")]
    NothingToExtract { subject: ExtractRef },

    #[error("the chapters cannot be extracted: there are none")]
    NoChaptersToExtract,

    #[error(
        "the chapters cannot be written into `{}` as text: they are more than a list of times \
         and names. A path that ends in `.xml` writes them as XML",
        path.display()
    )]
    ChaptersNotPlainForText { path: PathBuf },
}

/// What is wrong with the quality `quality` of an encode by `encoder` of
/// `codec`
fn quality_problem(encoder: VideoEncoder, codec: VideoCodec, quality: u8) -> String {
    let scale = encoder.quality_scale(codec);
    let (start, end) = (scale.range.start(), scale.range.end());
    // each word but ICQ is read from a consonant
    let article = if scale.word == "ICQ" { "an" } else { "a" };

    format!(
        "{} encodes at {article} {} of {start} to {end}, not {quality}",
        encoder.codec_encoder_name(codec),
        scale.word
    )
}

/// What is wrong with the parameter `name` that an expert setting gives
/// `encoder` for `codec`
pub(super) fn parameter_problem(
    encoder: VideoEncoder,
    codec: VideoCodec,
    name: &str,
    problem: &ParameterProblem,
) -> String {
    match problem {
        ParameterProblem::Unknown { nearest } => {
            let table = table_of(codec, encoder);
            let made_by = table.map_or_else(
                || encoder.codec_encoder_name(codec).to_owned(),
                ParameterTable::made_by,
            );
            let nearest = nearest.as_ref();
            let offered = nearest.map_or_else(String::new, |nearest| {
                format!("; the nearest is \"{nearest}\"")
            });

            format!("{made_by} has no parameter \"{name}\"{offered}")
        }
        ParameterProblem::Twice => format!("\"{name}\" is given more than once"),
        ParameterProblem::Closed { reason } => format!("\"{name}\" cannot be set: {reason}"),
        ParameterProblem::NoValue => format!("\"{name}\" has no value"),
        ParameterProblem::Value { value, takes } => {
            format!("\"{name}\" takes {takes}, not \"{value}\"")
        }
    }
}

/// What is wrong with the preset `preset` of an encode by `encoder` of
/// `codec`. `None` is a missing preset
fn preset_problem(encoder: VideoEncoder, codec: VideoCodec, preset: Option<Preset>) -> String {
    let name = encoder.codec_encoder_name(codec);
    match preset {
        Some(preset) => format!("{name} has no preset {preset}"),
        None => format!("{name} needs a preset"),
    }
}

/// What is wrong with the level of parallelism `level` of an encode by
/// `encoder` of `codec`
fn parallelism_problem(encoder: VideoEncoder, codec: VideoCodec, level: u8) -> String {
    let name = encoder.codec_encoder_name(codec);
    if !encoder.takes_parallelism(codec) {
        return format!("{name} takes no level of parallelism. SVT-AV1 alone does");
    }

    let (first, last) = (SVT_AV1_PARALLELISM.start(), SVT_AV1_PARALLELISM.end());
    format!("{name} has no level of parallelism {level}. Its levels go from {first} to {last}")
}

impl RemuxSpec {
    /// Check the spec against its sources and metadata files, collecting
    /// every problem rather than stopping at the first
    pub fn validate(&self, context: &PlanContext) -> Result<(), Vec<SpecError>> {
        let context = &*ops::as_the_mux_feeds(self, context);
        let PlanContext {
            sources: probes,
            files,
            chapter_files,
        } = context;
        let mut errors = Vec::new();

        if self.tracks.is_empty() {
            errors.push(SpecError::NoTracksSelected);
        }

        match &self.destination {
            Destination::InPlace => {
                errors.extend(in_place_blockers(self, context));
            }
            Destination::NewFile { path } => {
                if self.inputs().any(|source| same_path(source, path)) {
                    errors.push(SpecError::OutputIsInput);
                } else if path.is_dir() {
                    errors.push(SpecError::OutputIsDirectory);
                } else if names_a_folder(path) {
                    errors.push(SpecError::PathNamesFolder { path: path.clone() });
                } else if path.exists() {
                    let aliased = self
                        .inputs()
                        .any(|source| same_file::is_same_file(source, path).unwrap_or(false));
                    if aliased {
                        errors.push(SpecError::OutputIsInput);
                    } else if !self.may_replace(path) {
                        errors.push(SpecError::OutputExists);
                    } else if read_only(path) {
                        errors.push(SpecError::ReadOnly { path: path.clone() });
                    }
                }

                errors.extend(muxer_refusals(self, probes));
                errors.extend(broken_subtitle_texts(self, probes));
                errors.extend(nothing_left_to_write(self, probes));

                let staging = ops::remux::staging_path(path);
                if self
                    .read_sources()
                    .any(|source| same_path(source, &staging))
                {
                    errors.push(SpecError::InputIsStaging);
                }
            }
            Destination::Untouched => {
                let changes = changes(self, context);
                if changes.iter().any(Change::touches_container) {
                    errors.push(SpecError::UntouchedWithEdits);
                } else if self.extracts.is_empty() {
                    errors.push(SpecError::UntouchedNothingToDo);
                }
            }
        }

        // the tracks of the files. A derived track is found by the track
        // it is derived from
        let known: HashMap<TrackRef, (TrackKind, &TrackCommon)> = probes
            .iter()
            .enumerate()
            .flat_map(|(source, probe)| {
                probe.selectable().map(move |(kind, common)| {
                    let id = u64::from(common.index);
                    (TrackRef::new(source, id), (kind, common))
                })
            })
            .collect();

        let mut seen = std::collections::HashSet::new();
        for t in &self.tracks {
            let track = t.track_ref();
            if !seen.insert(track) {
                errors.push(SpecError::DuplicateTrack { track });
                continue;
            }
            if self.source_path(t.source).is_none() {
                errors.push(SpecError::UnknownSource { track });
                continue;
            }
            if let Some(tag) = &t.language
                && let Err(reason) = LanguageTag::parse(tag)
            {
                errors.push(SpecError::InvalidLanguage {
                    track,
                    tag: tag.clone(),
                    reason,
                });
            }
            // `EncodeHevcInWebm` checks a video encode
            let webm =
                matches!(&self.destination, Destination::NewFile { path } if wants_webm(path));
            let encoded = (self.transform(track)).is_some_and(|i| i.video_encode().is_some());
            // the reader names the codec of a fragmented MP4 file's track
            // apart (`TrackCommon::fragmented`)
            let of_fragmented =
                |common: &TrackCommon| common.fragmented.and_then(|track| track.codec_id);
            // a track of a file that is no Matroska file has no codec id
            let held_in_webm = |common: &TrackCommon| {
                let codec_id =
                    ops::extract::output_codec_id(self, track, common).or(of_fragmented(common));

                match codec_id {
                    Some(codec_id) => WEBM_CODECS.contains(&codec_id),
                    None => WEBM_CODEC_NAMES.contains(&common.codec.as_str()),
                }
            };
            if webm
                && !encoded
                && let Some((_, common)) = known.get(&track.base())
                && !held_in_webm(common)
            {
                // the codec as ffprobe names it, as the rest of the app does
                let encode = self.transform(track).and_then(Intents::audio_encode);
                let codec = encode.map_or(common.codec.as_str(), |e| e.codec.probe_name());
                let codec = codec.to_owned();
                errors.push(SpecError::NotInWebm { track, codec });
            }
            // a track that stays compressed is stored so in the output
            // (`Warning::KeptEncoded`), and WebM has no compression
            let stays_compressed = |common: &TrackCommon| {
                let mut compressions = common.content_encodings.iter().filter(|e| e.kind == 0);
                compressions.find_map(|e| unread_encoding(e.kind, e.algorithm))
            };
            if webm
                && !track.is_derived()
                && self.transform(track).is_none_or(|i| i.encode().is_none())
                && let Some((_, common)) = known.get(&track.base())
                && let Some(encoding) = stays_compressed(common)
            {
                errors.push(SpecError::CompressedInWebm { track, encoding });
            }
            // a copy keeps its RPUs, and a WebM file holds no record
            let video = probes.get(track.source).and_then(|p| p.video(track.id));
            let set = self.transform(track).and_then(Intents::video);
            if let Some(video) = video
                && webm_rules_out_copy(video, set, webm)
            {
                errors.push(SpecError::DolbyVisionInWebm { track });
            }

            match known.get(&track.base()) {
                None => errors.push(SpecError::UnknownTrack { track }),
                Some((kind, ..)) if *kind != t.kind => errors.push(SpecError::KindMismatch {
                    track,
                    spec: t.kind,
                    probed: *kind,
                }),
                // a derived track has no UID, so the UID of its source
                // track is not compared
                Some(_) if track.is_derived() => {}
                Some((_, common)) => {
                    if let (Some(spec), Some(probed)) = (t.uid, common.uid)
                        && spec != probed
                    {
                        errors.push(SpecError::UidMismatch {
                            track,
                            spec,
                            probed,
                        });
                    }
                }
            }
        }

        errors.extend(derived_blockers(self, &known));

        let mut kept = std::collections::HashSet::new();
        let mut attached: Vec<&PathBuf> = Vec::new();
        for a in &self.attachments {
            match a {
                AttachmentSelection::Keep(id) => {
                    if !kept.insert(*id) {
                        errors.push(SpecError::DuplicateAttachment { id: *id });
                    } else if !probes[0].attachments.iter().any(|p| p.id == *id) {
                        errors.push(SpecError::UnknownAttachment { id: *id });
                    }
                }
                AttachmentSelection::Attach { path, .. } => {
                    let metadata = std::fs::metadata(path);
                    let unreadable = match &metadata {
                        Err(_) => Some("it does not exist"),
                        Ok(m) if m.is_dir() => Some("it is a folder"),
                        Ok(m) if m.len() == 0 => Some("it is empty"),
                        Ok(_) => None,
                    };
                    let size = metadata.map_or(0, |m| m.len());
                    if let Some(reason) = unreadable {
                        let path = path.clone();
                        errors.push(SpecError::AttachUnreadable { path, reason });
                    } else if size > MAX_ATTACHED_FILE {
                        let path = path.clone();
                        errors.push(SpecError::AttachTooLarge { path, size });
                    } else if attached.iter().any(|p| same_path(p, path)) {
                        errors.push(SpecError::DuplicateAttach { path: path.clone() });
                    } else {
                        attached.push(path);
                    }
                }
            }
        }

        errors.extend(self.chapters.problems(&probes[0].chapters, chapter_files));

        let output = match &self.destination {
            Destination::NewFile { path } => Some(path.as_path()),
            Destination::InPlace | Destination::Untouched => None,
        };
        let mut extracted = std::collections::HashSet::new();
        let mut written: Vec<PathBuf> = Vec::new();
        for e in &self.extracts {
            let subject = e.subject();
            if !extracted.insert(subject) {
                errors.push(SpecError::DuplicateExtraction { subject });
                continue;
            }

            match subject {
                ExtractRef::Track(track) => match known.get(&track.base()) {
                    None => errors.push(SpecError::UnknownTrack { track }),
                    Some((.., common)) => {
                        let probe = &probes[track.source];
                        errors.extend(ops::extract::extraction_refusal(self, probe, track, common));
                    }
                },
                ExtractRef::Attachment(id) => {
                    if !probes[0].attachments.iter().any(|a| a.id == id) {
                        errors.push(SpecError::UnknownAttachment { id });
                    } else if !probes[0].container.extraction_reads_attachments() {
                        errors.push(SpecError::ExtractNotMatroska { subject });
                    }
                }
                // a job that leaves its input as it is keeps the chapters,
                // so what its output would hold is what the input holds
                ExtractRef::Chapters => {
                    let chapters = &probes[0].chapters;
                    let listed = (self.chapters).listed_in_output(chapters, chapter_files);
                    let format = ChapterFileFormat::written_at(e.path());
                    match listed {
                        ListedChapters::None => errors.push(SpecError::NoChaptersToExtract),
                        ListedChapters::Counted { .. } if format == ChapterFileFormat::Text => {
                            let path = e.path().to_owned();
                            errors.push(SpecError::ChaptersNotPlainForText { path });
                        }
                        ListedChapters::Plain(_) | ListedChapters::Counted { .. } => {}
                    }
                }
                ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => {
                    match known.get(&track.base()) {
                        None => errors.push(SpecError::UnknownTrack { track }),
                        Some((kind, _)) if *kind != TrackKind::Video => {
                            errors.push(SpecError::TransformKind {
                                track,
                                kind: TrackKind::Video,
                            });
                        }
                        // an AV1 stream of OBUs has no frame times, which an
                        // IVF file has
                        Some(_) if probes[track.source].container.is_obu_stream() => {
                            let obu_stream = SpecError::ObuStreamWithoutTimes { track };
                            if !errors.contains(&obu_stream) {
                                errors.push(obu_stream);
                            }
                        }
                        // the pass reads no unit of a scalable AV1 stream
                        Some(_)
                            if (probes[track.source].video(track.id))
                                .is_some_and(|video| video.av1_scalable) =>
                        {
                            let scalable = SpecError::ScalableAv1 { track };
                            if !errors.contains(&scalable) {
                                errors.push(scalable);
                            }
                        }
                        // the pass reads the metadata out of the stream.
                        // Matroska and a bare stream hand it over, and so
                        // does remuxkit's MP4 reader for a track it serves
                        Some((_, common))
                            if pass_unread(common, &probes[track.source].container).is_some() =>
                        {
                            let container = &probes[track.source].container;
                            if let Some(unread) = pass_unread(common, container) {
                                errors.push(unread.extraction_error(subject));
                            }
                        }
                        Some(_) => {
                            let intents = self.transform(track).and_then(Intents::video);
                            let rpu = matches!(subject, ExtractRef::Rpu(_));
                            let probe = &probes[track.source];
                            let container = &probe.container;
                            let video = probe.video(track.id);
                            let into_webm = self.keeps_in_webm(track);
                            let carried = |intents| {
                                video.is_some_and(|video| {
                                    if rpu {
                                        carries_rpu(video, intents, container, into_webm)
                                    } else {
                                        carries_hdr10plus(video, intents, container)
                                    }
                                })
                            };
                            // the extraction holds the track's own HDR10+,
                            // which the pass finds at version 1 alone
                            let own_hdr10plus =
                                !rpu && intents.is_none_or(|set| set.hdr10plus.is_none());
                            let unread_version = (video.filter(|_| own_hdr10plus))
                                .and_then(|video| require_hdr10plus_version_1(track, video).err());
                            // the encode's refusal names the cause. The
                            // output the extraction reads is never made
                            let encode_refused = container_refuses_encode(intents, container);

                            // the pass reads the metadata out of HEVC and AV1
                            // frames alone
                            if let Some(video) =
                                video.filter(|video| VideoCodec::of(video).is_none())
                            {
                                let codec = video.common.codec.clone();
                                errors.push(SpecError::ExtractNotHevcOrAv1 { subject, codec });
                            } else if let Some(error) = unread_version {
                                errors.push(error);
                            } else if !encode_refused && !carried(intents) {
                                // the source may carry what its transform drops
                                errors.push(match carried(None) {
                                    true => SpecError::NothingToExtract { subject },
                                    false => SpecError::NoneToExtract { subject },
                                });
                            }
                        }
                    }
                }
            }

            // every file it writes, the twin included
            for path in e.files(self, probes) {
                // the job already writes or reads the path
                let clashes = written
                    .iter()
                    .map(PathBuf::as_path)
                    .chain(output)
                    .chain(self.inputs())
                    .chain(self.chapters.file())
                    .any(|p| same_path(p, &path));
                let aliased = || {
                    self.inputs()
                        .any(|source| same_file::is_same_file(source, &path).unwrap_or(false))
                };

                if clashes || (path.exists() && aliased()) {
                    errors.push(SpecError::ExtractPathClash { path });
                } else if path.is_dir() {
                    errors.push(SpecError::ExtractIsDirectory { path });
                } else if names_a_folder(&path) {
                    errors.push(SpecError::PathNamesFolder { path });
                } else {
                    if path.exists() && !self.may_replace(&path) {
                        errors.push(SpecError::ExtractExists { path: path.clone() });
                    } else if read_only(&path) {
                        errors.push(SpecError::ReadOnly { path: path.clone() });
                    }
                    written.push(path);
                }
            }
        }

        errors.extend(mixed_gpu_encoders(self));

        // what the mux feeds, and whether the refusals of a new file tell of
        // the encodes it does not run, are the same for every track
        let fed_tracks = std::cell::OnceCell::new();
        let told_with_the_new_file = std::cell::OnceCell::new();
        let mut transformed = std::collections::HashSet::new();
        for t in &self.transforms {
            let track = t.track;
            if !transformed.insert(track) {
                errors.push(SpecError::DuplicateTransform { track });
                continue;
            }
            if self.source_path(track.source).is_none() {
                errors.push(SpecError::UnknownSource { track });
                continue;
            }
            let Some((kind, _)) = known.get(&track.base()) else {
                errors.push(SpecError::UnknownTrack { track });
                continue;
            };

            if t.intents.is_empty() {
                errors.push(SpecError::TransformEmpty { track });
            }

            // the container carries the transformed track only when it is
            // written anew. In place it keeps its own, and the in-place
            // blockers ask for the remux
            let kept = self.new_file_keeps(track);
            // an extraction of the track carries the transform as well, and
            // a metadata extraction the intents that show in it
            if !kept && !self.in_place() && !self.extractions_carry(track, &t.intents) {
                errors.push(SpecError::TransformUnused { track });
            }
            if *kind != t.intents.kind() {
                errors.push(SpecError::TransformKind {
                    track,
                    kind: t.intents.kind(),
                });
                continue;
            }
            let probe = &probes[track.source];
            match &t.intents {
                Intents::Video(set) => {
                    let container = &probe.container;
                    let Some(video) = probe.video(track.id) else {
                        continue;
                    };
                    let into_webm = self.keeps_in_webm(track);
                    if let Some(encode) = &set.encode {
                        let blockers =
                            video_encode_blockers(track, set, encode, video, container, into_webm);
                        errors.extend(blockers);
                        if into_webm && encode.codec == VideoCodec::Hevc {
                            errors.push(SpecError::EncodeHevcInWebm { track });
                        }
                        let own_file = ExtractRef::Track(track);
                        let extracted = self.extracts.iter().any(|e| e.subject() == own_file);
                        let square = video
                            .sample_aspect
                            .is_none_or(|shape| shape.num == shape.den);
                        if extracted && encode.codec == VideoCodec::Av1 && !square {
                            errors.push(SpecError::ExtractedAv1PixelShape { track });
                        }

                        // the carried frames go into IVF for the track's
                        // extraction. The carry writes it, or the mux's tap
                        // of the kept track
                        let carried =
                            carries_rpu_or_hdr10plus(video, Some(set), container, into_webm);
                        let ivf_by_the_carry =
                            extracted && encode.codec == VideoCodec::Av1 && carried;
                        if ivf_by_the_carry && dovi::frame_rate_fraction(video).is_none() {
                            errors.push(SpecError::ExtractedAv1FrameRate { track });
                        }
                        // the carry reads the source's units through the pass.
                        // An extraction of the track's metadata may have
                        // reported it already
                        let scalable = SpecError::ScalableAv1 { track };
                        if carried && video.av1_scalable && !errors.contains(&scalable) {
                            errors.push(scalable);
                        }
                    }
                    if set.dolby_vision.is_none() && set.hdr10plus.is_none() {
                        continue;
                    }

                    // an AV1 stream of OBUs has no frame times, which IVF
                    // has. An extraction of the track's metadata may have
                    // reported it already
                    if container.is_obu_stream() {
                        let obu_stream = SpecError::ObuStreamWithoutTimes { track };
                        if !errors.contains(&obu_stream) {
                            errors.push(obu_stream);
                        }

                        continue;
                    }
                    // the pass reads no unit of a scalable AV1 stream. An
                    // extraction or the carry may have reported it already
                    if video.av1_scalable {
                        let scalable = SpecError::ScalableAv1 { track };
                        if !errors.contains(&scalable) {
                            errors.push(scalable);
                        }

                        continue;
                    }
                    // an encode of an MP4 track the carry refuses leaves the
                    // track's own RPUs and HDR10+ out by itself. Their removal
                    // then reads nothing of the track, as across an encode of
                    // a Matroska track
                    let carry_refusal = mp4_carry_refusal(video, Some(set), container);
                    let removed_by_mp4_encode =
                        carry_refusal.is_some() && set.only_removes_across_encode();
                    // the conversion reads the stream itself, out of Matroska,
                    // a bare stream, or an MP4 track remuxkit's MP4 reader
                    // serves
                    if let Some(unread) = pass_unread(&video.common, container)
                        && !removed_by_mp4_encode
                    {
                        errors.push(unread.transform_error(track));
                        continue;
                    }
                    if let Some(refusal) = carry_refusal.filter(|_| !removed_by_mp4_encode) {
                        errors.push(SpecError::TransformMp4CarryRefused { track, refusal });
                        continue;
                    }
                    // a WebM file holds no record. A removal writes no RPUs
                    // into the track
                    let refused_by_webm = (set.dolby_vision.as_ref())
                        .is_some_and(|dv| webm_rules_out(dv.target, video, Some(set), into_webm));
                    let encoded = set.encode.is_some();
                    let codec = output_codec(video, set.encode.as_ref());
                    if refused_by_webm {
                        errors.push(SpecError::DolbyVisionInWebm { track });
                        continue;
                    }

                    // the pass writes IVF for the own extraction of an AV1
                    // track of a Matroska or an MP4 file, out of its copy
                    // when the job keeps the track. Its header names a frame
                    // rate, as the carry's does
                    let own_file = ExtractRef::Track(track);
                    let extracted = self.extracts.iter().any(|e| e.subject() == own_file);
                    let ivf_by_the_pass = extracted
                        && !encoded
                        && (container.is_matroska() || container.is_mp4())
                        && VideoCodec::of(video) == Some(VideoCodec::Av1);
                    if ivf_by_the_pass && dovi::frame_rate_fraction(video).is_none() {
                        errors.push(SpecError::ExtractedAv1FrameRate { track });
                    }
                    if let Some(dv) = &set.dolby_vision {
                        // an encode into another codec changes the profile
                        // the record names, P8.1 to P10.1. A track without a
                        // record gains one in a Matroska file
                        let changes_codec = codec != VideoCodec::of(video);
                        let recorded_anew = gains_record(video, self.written_into(track));
                        if dv.asks_nothing()
                            && set.hdr10plus.is_none()
                            && !changes_codec
                            && !recorded_anew
                        {
                            errors.push(SpecError::DolbyVisionChangesNothing { track });
                        }
                        // an encode's L5 offsets lie in the encoded picture
                        let (shown_width, shown_height) = video.shown_size();
                        let frame = match &set.encode {
                            Some(encode) => encode.picture_size(shown_width, shown_height),
                            None => (video.width, video.height),
                        };
                        // an encode leaves the track's own RPUs out on its
                        // own, so removing them reads none. RPUs from
                        // elsewhere are refused as without an encode
                        let removed_by_encode = encoded
                            && dv.target == DvTarget::Removed
                            && dv.source == RpuSource::Track;
                        // an IPT picture takes RPUs of profile 5 alone. Other
                        // RPUs still go into an RPU file written without the
                        // stream
                        let over_ipt =
                            foreign_rpus_over_ipt_picture(&dv.source, dv.target, video, files)
                                .filter(|_| self.writes_stream(track));
                        let rpu = match over_ipt {
                            Some((picture, rpus)) => Err(SpecError::IptPictureNeedsProfile5 {
                                track,
                                picture,
                                rpus,
                            }),
                            None => rpu_source(track, dv, video, probe, files, encoded),
                        };
                        match rpu {
                            _ if removed_by_encode => {}
                            Err(blocker) => errors.push(blocker),
                            Ok(rpu) => {
                                let gates =
                                    dolby_vision_gates(track, dv, video, codec, frame, rpu, files);
                                errors.extend(gates);
                            }
                        }
                    }
                    // HDR10+ written into an AV1 stream needs BT.2020. An
                    // encode's own blockers check the picture it carries
                    // HDR10+ into. An extraction of the metadata alone
                    // writes no stream
                    let writes_av1 =
                        !encoded && codec == Some(VideoCodec::Av1) && self.writes_stream(track);
                    let av1_colour = || match writes_av1 {
                        true => require_av1_hdr10plus_colour(track, video),
                        false => Ok(()),
                    };
                    match &set.hdr10plus {
                        Some(Hdr10Plus::Drop) if !has_hdr10plus(video) => {
                            errors.push(SpecError::NoHdr10Plus { track });
                        }
                        // an encode leaves the track's own HDR10+ out on its
                        // own, so dropping it reads none
                        Some(Hdr10Plus::Drop) if encoded => {}
                        // the Dolby Vision intent may have refused writing
                        // into the track's frames already
                        Some(Hdr10Plus::Drop) => {
                            let checked = require_hevc_or_av1(track, video);
                            if let Err(error) = checked
                                && !errors.contains(&error)
                            {
                                errors.push(error);
                            }
                        }
                        Some(Hdr10Plus::File(path)) => {
                            let checked = require_hevc_or_av1(track, video)
                                .and_then(|()| checked_json(track, path, video, files, false))
                                .and(av1_colour());
                            if let Err(error) = checked
                                && !errors.contains(&error)
                            {
                                errors.push(error);
                            }
                        }
                        Some(Hdr10Plus::Measured) => {
                            let checked = require_hevc_or_av1(track, video)
                                .and_then(|()| require_measurable(track, video, encoded))
                                .and(av1_colour());
                            // RPUs generated from the measurement may have
                            // reported this error already
                            if let Err(error) = checked
                                && !errors.contains(&error)
                            {
                                errors.push(error);
                            }
                        }
                        None => {}
                    }
                    // the pass finds the track's own HDR10+ at version 1
                    // alone. It would keep other messages beside the ones
                    // it writes, and drop none of them. RPUs generated from
                    // that HDR10+ may have reported this error already
                    if !encoded
                        && set.hdr10plus.is_some()
                        && let Err(error) = require_hdr10plus_version_1(track, video)
                        && !errors.contains(&error)
                    {
                        errors.push(error);
                    }
                }
                Intents::Audio(_) | Intents::Subtitle(_) => {
                    if let Some(sync) = t.intents.sync() {
                        if sync.asks_nothing() {
                            errors.push(SpecError::SyncMovesNothing { track });
                        }
                        if sync.shift_ms.unsigned_abs() > SYNC_SHIFT_MAX_MS {
                            errors.push(SpecError::SyncShiftTooLong { track });
                        }
                        // the muxer drops a frame moved before the file's
                        // start
                        let ends_secs = known.get(&track.base()).and_then(|(_, common)| {
                            Some(common.start_secs.unwrap_or(0.0) + common.duration_secs?)
                        });
                        if sync.stretch.is_none()
                            && let Some(ends_secs) = ends_secs
                            && -(sync.shift_ms as f64) / 1000.0 >= ends_secs
                        {
                            errors.push(SpecError::SyncEmptiesTrack { track });
                        }
                        if sync.stretch.is_some() && !TrackSync::can_stretch(t.intents.kind()) {
                            errors.push(SpecError::SyncStretchesAudio { track });
                        } else if let Some(stretch) =
                            sync.stretch.filter(|_| !sync.stretch_is_valid())
                        {
                            errors.push(SpecError::SyncStretchInvalid { track, stretch });
                        }

                        // the muxer applies a sync as it writes the output,
                        // so nothing else realizes it
                        if !kept {
                            errors.push(SpecError::SyncNotCarried { track });
                        }
                    }
                    if let Intents::Audio(AudioIntents {
                        encode: Some(encode),
                        ..
                    }) = t.intents
                        && let Some(audio) = probe.audio(track.id)
                    {
                        let container = &probe.container;
                        // a new file that remuxkit's muxer does not write is
                        // refused by what keeps it from the muxer, which
                        // names an encode that the mux does not run where
                        // the output keeps an encode
                        let fed_tracks = fed_tracks.get_or_init(|| ops::fed_tracks(self, probes));
                        let fed = fed_tracks.contains(&track.base())
                            || *told_with_the_new_file.get_or_init(|| {
                                let writer = ops::new_file_writer(self, probes);
                                let refused = matches!(writer, Some(NewFileWriter::Refused(_)));

                                refused
                                    && ops::new_file_refusals_tell_of_unfed_encodes(self, probes)
                            });
                        let blockers = audio_encode_blockers(track, encode, audio, container, fed);
                        errors.extend(blockers);
                    }
                }
            }
        }

        // the pass reads each frame as its block stores it, which the
        // demuxer does not decode. ffmpeg decodes the frames of a track that
        // is only encoded
        let read_by_the_pass = |t: &&TrackTransform| {
            let Some(set) = t.intents.video() else {
                return false;
            };
            if set.encode.is_none() {
                return true;
            }

            let into_webm = self.keeps_in_webm(t.track);
            probes.get(t.track.source).is_some_and(|probe| {
                probe.video(t.track.id).is_some_and(|video| {
                    carries_rpu_or_hdr10plus(video, Some(set), &probe.container, into_webm)
                })
            })
        };
        let converted = (self.transforms.iter())
            .filter(read_by_the_pass)
            .map(|t| t.track);
        let extracted = self.extracts.iter().filter_map(|e| match e.subject() {
            ExtractRef::Rpu(track) | ExtractRef::Hdr10Plus(track) => Some(track),
            ExtractRef::Track(_) | ExtractRef::Attachment(_) | ExtractRef::Chapters => None,
        });
        let mut encoded = Vec::new();
        for track in converted.chain(extracted) {
            let common = known.get(&track.base()).map(|(_, common)| common);
            if common.is_some_and(|c| c.content_encoding_algorithms.is_some())
                && !encoded.contains(&track)
            {
                encoded.push(track);
                errors.push(SpecError::EncodedFrames { track });
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// Whether an edit in place can realize this spec against this source:
    /// a Matroska file, at least one change, and no change that needs a
    /// full remux
    pub fn in_place_possible(&self, context: &PlanContext) -> bool {
        in_place_blockers(self, context).is_empty()
    }

    /// Every file the job reads: the sources, the metadata files
    /// and the files it attaches
    fn inputs(&self) -> impl Iterator<Item = &Path> {
        self.read_sources()
            .chain(self.hdr_metadata_files())
            .chain(self.attached_files().map(|(path, _)| path))
    }
}

/// `become P8.1; it can keep its profile, or be dropped`. The targets take
/// the names of a track of `codec`. `kept` is the RPUs kept, when the codec
/// changes their profile
fn target_choices(
    target: DvTarget,
    allowed: &[DvTarget],
    codec: Option<VideoCodec>,
    kept: Option<KeptRpus>,
) -> String {
    let what = |t: DvTarget| match (t, kept) {
        (DvTarget::Keep, Some(kept)) => format!("keep its RPUs as {kept}"),
        (DvTarget::Keep, None) => "keep its profile".to_owned(),
        (DvTarget::Removed, _) => "be dropped".to_owned(),
        (t, _) => format!("become {}", t.name_in(codec)),
    };
    let choices: Vec<String> = allowed.iter().map(|t| what(*t)).collect();

    match choices.split_last() {
        None => what(target),
        Some((only, [])) => format!("{}; it can only {only}", what(target)),
        Some((last, rest)) => format!("{}; it can {}, or {last}", what(target), rest.join(", ")),
    }
}

/// A day. A longer shift moves a track away from any film
const SYNC_SHIFT_MAX_MS: u64 = 24 * 60 * 60 * 1000;

/// The CodecIDs of the tracks a WebM file holds, as remuxkit's muxer
/// writes one
const WEBM_CODECS: &[&str] = &["V_VP8", "V_VP9", "V_AV1", "A_VORBIS", "A_OPUS"];

/// The codecs of `WEBM_CODECS` by the names ffprobe gives them
const WEBM_CODEC_NAMES: &[&str] = &["vp8", "vp9", "av1", "vorbis", "opus"];

/// The refusals of a job of `spec` that writes a new file, which remuxkit's
/// muxer does not write (`ops::new_file_writer`): each thing that keeps the
/// job from the muxer (`ops::mux::kept_from_the_muxer`). `probes` holds the
/// probe of each source. Validate refuses a job for what writes it here
/// alone.
///
/// A file and a track are named once. A kept track that the mux does not
/// write as the spec asks is refused by an error of its own
/// (`NotForTheMuxer::SpecRefused`)
fn muxer_refusals(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<SpecError> {
    let writer = ops::new_file_writer(spec, probes);
    if !matches!(writer, Some(NewFileWriter::Refused(_))) {
        return Vec::new();
    }

    (ops::mux::kept_from_the_muxer(spec, probes).into_iter())
        .filter_map(muxer_refusal)
        .collect()
}

/// The refusal of `not_for_the_muxer`, a thing that keeps a job from the
/// muxer. `None` for what validate refuses by an error of its own
pub(crate) fn muxer_refusal(not_for_the_muxer: NotForTheMuxer) -> Option<SpecError> {
    match not_for_the_muxer {
        NotForTheMuxer::File { path, refusal } => Some(SpecError::FileRefused { path, refusal }),
        NotForTheMuxer::Track { track, refusal } => {
            Some(SpecError::TrackRefused { track, refusal })
        }
        NotForTheMuxer::Encode { track, refusal } => {
            Some(SpecError::EncodeRefused { track, refusal })
        }
        NotForTheMuxer::NoNewFile | NotForTheMuxer::SpecRefused { .. } => None,
    }
}

/// The refusal of a new file of `spec` whose every kept track the output
/// leaves out. `probes` holds the probe of each source. A job that also
/// extracts is refused too: its new file would hold no track
fn nothing_left_to_write(spec: &RemuxSpec, probes: &[MediaInfo]) -> Option<SpecError> {
    let left_out: Option<Vec<(TrackRef, LeftOut)>> = (spec.tracks.iter())
        .map(|t| {
            let track = t.track_ref();
            let probe = probes.get(track.source)?;
            Some((track, ops::mux::left_out_of_the_output(spec, probe, track)?))
        })
        .collect();

    left_out
        .filter(|left_out| !left_out.is_empty())
        .map(|left_out| SpecError::NothingLeftToWrite { left_out })
}

/// The words of `NothingLeftToWrite`: each track and why it is left out
fn left_out_words(left_out: &[(TrackRef, LeftOut)]) -> String {
    let words: Vec<String> = (left_out.iter())
        .map(|(track, reason)| format!("track {track} {reason}"))
        .collect();

    words.join("; ")
}

/// `track 0 to HEVC on NVENC and track A0 to HEVC on AMF`
fn gpu_encodes_words(encodes: &[(TrackRef, VideoEncoder, VideoCodec)]) -> String {
    let mut words: Vec<String> = (encodes.iter())
        .map(|(track, encoder, codec)| format!("track {track} to {codec} on {}", encoder.label()))
        .collect();
    let last = words.pop().unwrap_or_default();

    match words.is_empty() {
        true => last,
        false => format!("{} and {last}", words.join(", ")),
    }
}

/// The refusal of each SubRip file or script of a kept track, where the
/// file has a line that would break the track remuxkit's muxer writes of it
/// (`IrregularLine::breaks_the_track`). Each file is refused once
fn broken_subtitle_texts(spec: &RemuxSpec, probes: &[MediaInfo]) -> Vec<SpecError> {
    let mut sources: Vec<(usize, IrregularTextLine)> = (irregular_text_lines(spec, probes))
        .into_iter()
        .filter(|(_, line)| line.kind.breaks_the_track())
        .map(|(track, line)| (track.source, line))
        .collect();
    sources.sort_by_key(|(source, _)| *source);
    sources.dedup_by_key(|(source, _)| *source);

    (sources.into_iter())
        .filter_map(|(source, line)| {
            let path = spec.source_path(source)?.to_owned();
            Some(SpecError::BrokenSubtitleText { path, line })
        })
        .collect()
}

/// Whether `path` ends in a separator, `.` or `..`
fn names_a_folder(path: &Path) -> bool {
    let path = path.as_os_str().to_string_lossy();
    let last = path
        .rsplit(std::path::is_separator)
        .next()
        .unwrap_or_default();

    path.ends_with(std::path::is_separator) || matches!(last, "." | "..")
}

/// Whether the file at `path` is marked read-only where that stops the
/// job's final rename from replacing it. Only Windows refuses
fn read_only(path: &Path) -> bool {
    cfg!(windows) && std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly())
}

/// What is wrong with each derived track `spec` names. A derived track is
/// an audio track that an encode makes, and its selection names no UID.
/// `known` holds the tracks of the files. A derived track of a track that
/// is not among them is reported where the spec names it
fn derived_blockers(
    spec: &RemuxSpec,
    known: &HashMap<TrackRef, (TrackKind, &TrackCommon)>,
) -> Vec<SpecError> {
    let mut errors = Vec::new();
    for track in spec.derived_tracks() {
        let Some((kind, _)) = known.get(&track.base()) else {
            continue;
        };
        if *kind != TrackKind::Audio {
            errors.push(SpecError::DerivedKind { track, kind: *kind });
            continue;
        }

        if spec.transform(track).and_then(Intents::encode).is_none() {
            errors.push(SpecError::DerivedWithoutEncode { track });
        }

        let names_uid = |t: &TrackSelection| t.track_ref() == track && t.uid.is_some();
        if spec.tracks.iter().any(names_uid) {
            errors.push(SpecError::DerivedWithUid { track });
        }
    }

    errors
}

/// What stops `encode` of the audio `track`, by what the probe says of
/// the track and its container. `fed` says whether remuxkit's muxer feeds
/// the track to the encode as the reader of its file reads it. A track of a
/// job whose new file the muxer does not write counts as fed, since the job
/// is refused by what keeps it from the muxer
fn audio_encode_blockers(
    track: TrackRef,
    encode: AudioEncode,
    audio: &AudioTrack,
    container: &ContainerInfo,
    fed: bool,
) -> Vec<SpecError> {
    let AudioEncode {
        codec,
        bitrate_kbps,
        downmix,
    } = encode;
    let mut errors = Vec::new();

    // ffmpeg's own read of an MPEG stream times its sound unlike the
    // remux. The mux feeds the frames and the times of the plain remux
    if let Some(format) = mpeg_stream(container).filter(|_| !fed) {
        errors.push(SpecError::EncodeContainer { track, format });
    }
    // a downmix to as many channels moves them to another layout
    let named = audio.channel_layout.as_deref();
    let laid_out = named.or_else(|| audio.channels.and_then(default_layout));
    if let (Some(downmix), Some(channels)) = (downmix, audio.channels)
        && (downmix.channels() > channels
            || (downmix.channels() == channels && laid_out == Some(downmix.layout())))
    {
        errors.push(SpecError::DownmixNotFewer {
            track,
            downmix,
            channels,
        });
    }

    // a downmix comes out in a layout every encoder takes
    if encode.downmix_for(audio.channels).is_none() {
        let named = audio.channel_layout.as_deref();
        let layout = named.or_else(|| audio.channels.and_then(default_layout));
        let refused = layout.filter(|layout| codec.takes(layout) == Takes::Refused);
        let over = audio.channels.filter(|n| *n > codec.max_channels());
        let layout = (refused.map(str::to_owned)).or_else(|| over.map(|n| format!("{n} channels")));
        if let Some(layout) = layout {
            errors.push(SpecError::EncodeLayout {
                track,
                codec,
                layout,
            });
        }
    }
    if codec == AudioCodec::Flac && exceeds_flac(audio) {
        errors.push(SpecError::EncodeSampleFormat { track });
    }

    // unknown channels take the rates of the encoder's most, and an
    // unknown sample rate those of 48 kHz
    let channels = encode.encoded_channels(audio.channels);
    let channels = channels.unwrap_or(codec.max_channels());
    let rates = codec.rates(channels, audio.sample_rate.unwrap_or(48_000));
    match (rates, bitrate_kbps) {
        (Some(_), None | Some(0)) => {
            errors.push(SpecError::EncodeNeedsBitrate { track, codec });
        }
        (None, Some(_)) => {
            errors.push(SpecError::EncodeBitrateLossless { track, codec });
        }
        (Some(rates), Some(kbps)) if !rates.contains(kbps) => {
            errors.push(SpecError::EncodeBitrate {
                track,
                codec,
                kbps,
                rates,
            });
        }
        _ => {}
    }

    errors
}

/// The name of the MPEG stream format `container` is
fn mpeg_stream(container: &ContainerInfo) -> Option<&'static str> {
    let format = container.format.as_deref()?;
    format.split(',').find_map(|name| match name {
        "mpegts" => Some("MPEG-TS"),
        "mpeg" => Some("MPEG-PS"),
        _ => None,
    })
}

/// Whether the samples of `audio` are more than FLAC holds: floats, or
/// integers of more than 24 bits
pub fn exceeds_flac(audio: &AudioTrack) -> bool {
    let codec = audio.common.codec.as_str();
    let wide = ["pcm_f", "pcm_s32", "pcm_u32", "pcm_s64"];

    wide.iter().any(|prefix| codec.starts_with(prefix))
        || audio.bit_depth.is_some_and(|bits| bits > 24)
}

/// Why this spec cannot run in place; empty = an edit in place can realize
/// it against this source
fn in_place_blockers(spec: &RemuxSpec, context: &PlanContext) -> Vec<SpecError> {
    let mut errors = Vec::new();

    if !context.sources[0].container.is_matroska() {
        errors.push(SpecError::InPlaceNotMatroska);
    }
    // an edit in place writes into the file itself, on every system
    let read_only = std::fs::metadata(&spec.input).is_ok_and(|m| m.permissions().readonly());
    if read_only {
        errors.push(SpecError::ReadOnly {
            path: spec.input.clone(),
        });
    }

    let changes = changes(spec, context);
    let remuxes: Vec<&Change> = changes.iter().filter(|c| c.needs_remux()).collect();
    if remuxes.is_empty() && !changes.iter().any(Change::touches_container) {
        errors.push(SpecError::InPlaceNothingToDo);
    }

    for change in remuxes {
        errors.push(SpecError::InPlaceNeedsRemux {
            change: change.to_string(),
        });
    }

    errors
}

/// Why the picture of a video track cannot be measured for HDR10+. Each
/// message reads as the end of a sentence about the track
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize)]
pub enum MeasureBlocker {
    #[error("is {0}-bit: HDR10+ is measured only on a 10-bit picture")]
    BitDepth(u8),

    /// The chroma layout, such as `4:2:2`, or the pixel format when its
    /// layout is not known. `None` when the track has no pixel format
    #[error(
        "is {}: HDR10+ is measured only on a 4:2:0 picture",
        .0.as_deref().unwrap_or("of an unknown pixel format")
    )]
    Subsampling(Option<String>),

    /// The matrix the track declares, or else the one its frames carry.
    /// `None` when neither names a known one
    #[error(
        "{}: HDR10+ is measured only with the BT.2020 non-constant matrix",
        matrix_phrase(.0.as_deref())
    )]
    Matrix(Option<String>),

    #[error("is interlaced: HDR10+ is measured only on a progressive picture")]
    Interlaced,

    #[error("is turned by its container: the picture measured would not be the one shown")]
    Turned,

    /// The profile of a P5 or P10.0 track
    #[error(
        "is Dolby Vision {}: its picture is IPT, not HDR10",
        crate::changes::profile(*.0)
    )]
    IptPicture(DvProfile),
}

/// How a message says which matrix a track has, such as `has the bt709
/// matrix`
fn matrix_phrase(matrix: Option<&str>) -> String {
    match matrix {
        Some(matrix) => format!("has the {matrix} matrix"),
        None => "declares no matrix".to_owned(),
    }
}

/// Why the picture of `video` cannot be measured for HDR10+. The transfer
/// is not checked here
pub(super) fn measure_blocker(video: &VideoTrack) -> Option<MeasureBlocker> {
    if let Some(profile) = ipt_picture(video) {
        return Some(MeasureBlocker::IptPicture(profile));
    }

    let pix_fmt = video.pix_fmt.as_deref();
    let depth =
        (pix_fmt.filter(|pix_fmt| pix_fmt.starts_with("yuv420p"))).and_then(pix_fmt_bit_depth);
    match depth {
        Some(10) => {}
        Some(depth) => return Some(MeasureBlocker::BitDepth(depth)),
        None => {
            let layout = pix_fmt.map(|pix_fmt| chroma_layout(pix_fmt).to_owned());
            return Some(MeasureBlocker::Subsampling(layout));
        }
    }

    if !is_bt2020_matrix(video) {
        let declared = video.color.matrix.as_deref();
        let decoded = (video.bitstream.as_ref()).and_then(|b| b.color.matrix.as_deref());
        let matrix = declared.or(decoded).filter(|&matrix| matrix != "unknown");
        return Some(MeasureBlocker::Matrix(matrix.map(str::to_owned)));
    }

    if is_interlaced(video) {
        return Some(MeasureBlocker::Interlaced);
    }

    if video.turned_by_container {
        return Some(MeasureBlocker::Turned);
    }

    None
}

/// Why the pass does not read a track's frames
pub(super) enum PassUnread {
    /// The track's file is neither Matroska, a bare stream nor MP4
    Container,
    /// remuxkit's MP4 reader does not serve the track for the pass
    Mp4(Mp4Refusal),
}

impl PassUnread {
    /// The refusal of the extraction `subject`, the RPUs or the HDR10+ of
    /// the track
    fn extraction_error(self, subject: ExtractRef) -> SpecError {
        match self {
            PassUnread::Container => SpecError::ExtractNotMatroska { subject },
            PassUnread::Mp4(refusal) => SpecError::ExtractMetadataMp4Refused { subject, refusal },
        }
    }

    /// The refusal of a change of the Dolby Vision or the HDR10+ of `track`
    fn transform_error(self, track: TrackRef) -> SpecError {
        match self {
            PassUnread::Container => SpecError::TransformContainerUnread { track },
            PassUnread::Mp4(refusal) => SpecError::TransformMp4Refused { track, refusal },
        }
    }
}

/// Why the pass does not read the frames of `common`, a track of a file in
/// `container`. `None` when it reads them. The pass reads a Matroska file
/// and a bare stream. It reads an MP4 track that remuxkit's MP4 reader
/// serves for it
pub(super) fn pass_unread(common: &TrackCommon, container: &ContainerInfo) -> Option<PassUnread> {
    match common.mp4_answer(container, Mp4Feature::Pass) {
        Some(Mp4Answer::Served) => None,
        Some(Mp4Answer::Refused(refusal)) => Some(PassUnread::Mp4(refusal)),
        None if container.is_matroska() || container.is_bare_stream() => None,
        None => Some(PassUnread::Container),
    }
}

/// The chroma layout of the pixel format `pix_fmt`, such as `4:2:2`, or
/// `pix_fmt` itself when its layout is not known
fn chroma_layout(pix_fmt: &str) -> &str {
    let layouts = [
        ("yuv422", "4:2:2"),
        ("yuv444", "4:4:4"),
        ("yuv440", "4:4:0"),
    ];
    layouts
        .iter()
        .find_map(|&(prefix, layout)| pix_fmt.starts_with(prefix).then_some(layout))
        .unwrap_or(pix_fmt)
}

/// Refuse `video` unless its picture can be measured for HDR10+. Only a
/// PQ picture can be. An IPT picture is named as such, whatever transfer it
/// declares. An encode refuses an interlaced or turned picture itself.
/// Those two blockers are skipped when `encoded`
fn require_measurable(track: TrackRef, video: &VideoTrack, encoded: bool) -> Result<(), SpecError> {
    let blocker = measure_blocker(video);
    if let Some(MeasureBlocker::IptPicture(profile)) = blocker {
        let blocker = MeasureBlocker::IptPicture(profile);
        return Err(SpecError::MeasureBlocked { track, blocker });
    }
    if !is_pq(video) {
        return Err(SpecError::Hdr10PlusNeedsPq {
            track,
            found: video.hdr,
        });
    }

    match blocker {
        Some(MeasureBlocker::Interlaced | MeasureBlocker::Turned) if encoded => Ok(()),
        Some(blocker) => Err(SpecError::MeasureBlocked { track, blocker }),
        None => Ok(()),
    }
}

/// Why the video `track` of `probe` has no Dolby Vision to work on
pub(super) fn dolby_vision_blocker(track: TrackRef, probe: &MediaInfo) -> Option<SpecError> {
    let video = probe.video(track.id)?;

    match video.rpu {
        Some(_) => None,
        None if video.bitstream.as_ref().is_some_and(|b| b.dv_rpu) => {
            Some(SpecError::DolbyVisionRpuUnread { track })
        }
        // a record with nothing behind it has nothing to convert
        None if video.dovi.is_some() => Some(SpecError::DolbyVisionWithoutRpu { track }),
        None => Some(SpecError::NotDolbyVision {
            track,
            found: video.hdr,
        }),
    }
}

/// What the target and the edits of `dolby_vision` break, given `rpu`,
/// the RPU the pass starts from, and `video`, the track it is written
/// into. The output's copy of the track is of `codec`. The frame is the
/// picture the output holds
fn dolby_vision_gates(
    track: TrackRef,
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
    codec: Option<VideoCodec>,
    (frame_width, frame_height): (u32, u32),
    rpu: Option<RpuInfo>,
    files: &HdrMetadataFiles,
) -> Vec<SpecError> {
    let mut errors = Vec::new();

    let allowed = targets(video, &dolby_vision.source, files, codec);
    let (_, from) = starting_rpu(dolby_vision, video, files);
    // the track's own RPUs say 8.1, under a record of 8.1 or of 10.1, or
    // under none
    let already_81 = dolby_vision.target == DvTarget::Profile81
        && dolby_vision.source == RpuSource::Track
        && from.map(DvProfile::said_by_rpus) == Some(DvProfile::P8 { compat_id: 1 });
    if !allowed.contains(&dolby_vision.target) {
        errors.push(match KeptRpus::of(rpu, from, codec, video) {
            Some(kept) if already_81 => SpecError::DolbyVisionAlready81 { track, kept },
            _ => SpecError::DolbyVisionTargetUnavailable {
                track,
                target: dolby_vision.target,
                allowed,
                codec,
                kept: kept_rpus(dolby_vision, video, files, codec),
            },
        });
    }
    if dolby_vision.target == DvTarget::Removed && dolby_vision.has_edit() {
        errors.push(SpecError::DolbyVisionRemovedExclusive { track });
    }
    if let Some(ActiveArea::Offsets {
        left,
        right,
        top,
        bottom,
    }) = dolby_vision.active_area
        && (u32::from(left) + u32::from(right) >= frame_width
            || u32::from(top) + u32::from(bottom) >= frame_height)
    {
        errors.push(SpecError::ActiveAreaExceedsFrame { track });
    }
    // a generated RPU is CM v4.0, so it has the blocks to remove
    if dolby_vision.cm_version.is_some() && rpu.is_some_and(|r| r.dm_version != 2) {
        errors.push(SpecError::DolbyVisionCmAlready { track });
    }

    errors
}

/// The RPU the pass starts from: the track's own, the file's first, or
/// `None` for a generated one. `encoded` says whether the track is encoded
fn rpu_source(
    track: TrackRef,
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
    probe: &MediaInfo,
    files: &HdrMetadataFiles,
    encoded: bool,
) -> Result<Option<RpuInfo>, SpecError> {
    match &dolby_vision.source {
        RpuSource::Track => {
            require_hevc_or_av1(track, video)?;
            match dolby_vision_blocker(track, probe) {
                Some(blocker) => Err(blocker),
                None => Ok(video.rpu),
            }
        }
        RpuSource::File(path) => {
            require_hevc_or_av1(track, video)?;
            if !is_pq(video) && !is_hlg(video) {
                return Err(SpecError::DolbyVisionNeedsHdr {
                    track,
                    found: video.hdr,
                });
            }

            checked_rpu_file(track, path, video, files).map(Some)
        }
        RpuSource::Hdr10Plus { peak, file } => {
            require_hevc_or_av1(track, video)?;
            if peak.needs_measurement() {
                return Err(SpecError::BrightestBlockWithoutMeasurement { track });
            }

            match file {
                Some(path) => checked_json(track, path, video, files, true)?,
                None if !has_hdr10plus(video) => {
                    return Err(SpecError::NoHdr10PlusToGenerate { track });
                }
                None => require_hdr10plus_version_1(track, video)?,
            }
            require_generated_level6(track, dolby_vision, video)?;

            Ok(None)
        }
        RpuSource::MeasuredHdr10Plus { .. } => {
            require_hevc_or_av1(track, video)?;
            require_measurable(track, video, encoded)?;
            require_generated_level6(track, dolby_vision, video)?;

            Ok(None)
        }
    }
}

/// Refuse a generated RPU without the L6 values it needs. They come from
/// the edit, or else from the track's mastering display
fn require_generated_level6(
    track: TrackRef,
    dolby_vision: &DolbyVision,
    video: &VideoTrack,
) -> Result<(), SpecError> {
    match dolby_vision.level6.or_else(|| video.level6()) {
        None => Err(SpecError::GeneratedWithoutLevel6 { track }),
        Some(l6) if l6.max_display_mastering_luminance == 0 => {
            Err(SpecError::GeneratedLevel6WithoutPeak { track })
        }
        Some(_) => Ok(()),
    }
}

/// Refuse the HDR10+ metadata of `video` unless it is at application
/// version 1, the one version the passes read. A pass would lose it
/// without a word
fn require_hdr10plus_version_1(track: TrackRef, video: &VideoTrack) -> Result<(), SpecError> {
    match unread_hdr10plus_version(video) {
        Some(version) => Err(SpecError::Hdr10PlusVersion { track, version }),
        None => Ok(()),
    }
}

/// Refuse `video` unless it is HEVC or AV1. The passes read, write and
/// measure the frames of those two codecs alone, encoded or not
fn require_hevc_or_av1(track: TrackRef, video: &VideoTrack) -> Result<(), SpecError> {
    match VideoCodec::of(video) {
        Some(_) => Ok(()),
        None => Err(not_hevc_or_av1(track, video)),
    }
}

/// Refuse HDR10+ written into the AV1 track `video` unless its picture is
/// PQ with BT.2020 primaries and matrix (HDR10+ AV1 2.2.1). PQ alone is
/// checked where HDR10+ is written into any codec
fn require_av1_hdr10plus_colour(track: TrackRef, video: &VideoTrack) -> Result<(), SpecError> {
    if is_wide_gamut(video) {
        Ok(())
    } else {
        Err(SpecError::Av1Hdr10PlusColour { track })
    }
}

/// The refusal of `video`, whose codec no pass reads
fn not_hevc_or_av1(track: TrackRef, video: &VideoTrack) -> SpecError {
    SpecError::NotHevcOrAv1 {
        track,
        codec: video.common.codec.clone(),
    }
}

/// What the file at `path` was read to hold, or why it cannot be used
fn read<'a>(
    track: TrackRef,
    path: &Path,
    files: &'a HdrMetadataFiles,
) -> Result<&'a HdrMetadataFile, SpecError> {
    match files.get(path) {
        Some(Ok(file)) => Ok(file),
        Some(Err(error)) => Err(unreadable(track, path, error.to_string())),
        None => Err(unreadable(track, path, "the file was not read".to_owned())),
    }
}

fn unreadable(track: TrackRef, path: &Path, reason: String) -> SpecError {
    SpecError::HdrMetadataFileUnreadable {
        track,
        path: path.to_owned(),
        reason,
    }
}

/// The first RPU of the file at `path`, once the file is read
fn checked_rpu_file(
    track: TrackRef,
    path: &Path,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
) -> Result<RpuInfo, SpecError> {
    let (count, first) = match read(track, path, files)? {
        HdrMetadataFile::Rpu { count, first } => (*count, *first),
        HdrMetadataFile::Hdr10Plus { .. } => {
            let reason = "the file holds HDR10+ metadata, not RPUs".to_owned();
            return Err(unreadable(track, path, reason));
        }
    };
    // an unknown frame count is checked at the end of the pass
    if let Some(frames) = video.common.frames.filter(|frames| *frames != count) {
        return Err(SpecError::RpuFileCount {
            track,
            rpus: count,
            frames,
        });
    }
    if file_targets(video, first).is_empty() {
        return Err(SpecError::RpuFileProfile {
            track,
            profile: first.profile,
        });
    }

    Ok(first)
}

/// Whether the HDR10+ JSON at `path` can be written into `video`, or
/// generate its RPUs when `generating`. Generating lays its shots out by
/// the scene summary, so the summary must cover the frames
fn checked_json(
    track: TrackRef,
    path: &Path,
    video: &VideoTrack,
    files: &HdrMetadataFiles,
    generating: bool,
) -> Result<(), SpecError> {
    if !is_pq(video) {
        return Err(SpecError::Hdr10PlusNeedsPq {
            track,
            found: video.hdr,
        });
    }
    let (count, scenes_cover_frames) = match read(track, path, files)? {
        HdrMetadataFile::Hdr10Plus {
            count,
            scenes_cover_frames,
        } => (*count, *scenes_cover_frames),
        HdrMetadataFile::Rpu { .. } => {
            let reason = "the file holds RPUs, not HDR10+ metadata".to_owned();
            return Err(unreadable(track, path, reason));
        }
    };
    if generating && !scenes_cover_frames {
        let reason = "its scene summary does not cover its frames in order, which generating needs"
            .to_owned();
        return Err(unreadable(track, path, reason));
    }
    match video.common.frames {
        Some(frames) if frames != count => Err(SpecError::Hdr10PlusFileCount {
            track,
            entries: count,
            frames,
        }),
        // an unknown frame count is checked at the end of the pass
        Some(_) | None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::PipedTrackRefusal;
    use crate::probe::{
        BitstreamInfo, CodedHeaders, DoviInfo, DvProfile, Enhancement, FfprobeValue, Hdr10Info,
        HdrMetadataFileError, Level6, RpuInfo, Track,
    };
    use crate::spec::{
        CmVersion, DolbyVision, DvTarget, Extraction, Hdr10Plus, Offer, PeakSource,
        SubtitleIntents, TrackSelection, TrackSync, TrackTransform, VideoIntents, offers,
    };
    // a test of another kind of file than Matroska sets its format
    use crate::testing::numbered_matroska_info as info;
    use crate::testing::{
        as_av1_track, attachment, give_tracks_numbers_and_uids, hdr10, plan_context, read_as_mp4,
        subtitle, video, x265_encode,
    };
    use std::path::Path;
    use std::slice::from_ref;

    fn audio(index: u32, uid: Option<u64>) -> Track {
        let mut track = crate::testing::audio(index);
        track.common_mut().unwrap().uid = uid;
        track
    }

    #[test]
    fn attachment_selections_validate() {
        let mut info = info(vec![video(0)]);
        info.attachments.push(attachment(1));
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join("cover.png");
        std::fs::write(&cover, b"png").unwrap();
        let empty = dir.path().join("empty.ttf");
        std::fs::write(&empty, b"").unwrap();
        let attach = |path: &Path| AttachmentSelection::Attach {
            path: path.to_owned(),
            name: None,
        };

        spec.attachments.push(AttachmentSelection::Keep(1));
        spec.attachments.push(AttachmentSelection::Keep(9));
        spec.attachments.extend([
            attach(&cover),
            AttachmentSelection::Attach {
                path: cover.clone(),
                name: Some("cover_land.png".into()),
            },
            attach(&empty),
            attach(dir.path()),
            attach(&dir.path().join("missing.ttf")),
        ]);

        let unreadable = |path: PathBuf, reason| SpecError::AttachUnreadable { path, reason };
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![
                SpecError::DuplicateAttachment { id: 1 },
                SpecError::UnknownAttachment { id: 9 },
                SpecError::DuplicateAttach { path: cover },
                unreadable(empty, "it is empty"),
                unreadable(dir.path().to_owned(), "it is a folder"),
                unreadable(dir.path().join("missing.ttf"), "it does not exist"),
            ])
        );
    }

    #[test]
    fn validate_rejects_unknown_duplicate_empty() {
        let info = info(vec![audio(0, None)]);

        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        spec.tracks.push(spec.tracks[0].clone());
        spec.tracks.push(TrackSelection {
            id: 9,
            ..spec.tracks[0].clone()
        });
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![
                SpecError::DuplicateTrack {
                    track: TrackRef::input(0)
                },
                SpecError::UnknownTrack {
                    track: TrackRef::input(9)
                },
            ])
        );

        let mut empty = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        empty.tracks.clear();
        assert_eq!(
            empty.validate(&plan_context(&info)),
            Err(vec![SpecError::NoTracksSelected])
        );
    }

    #[test]
    fn a_language_names_registered_subtags() {
        let info = info(vec![audio(0, None), audio(1, None)]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");
        spec.tracks[0].language = Some("gsw".to_owned());
        spec.tracks[1].language = Some("en-UK".to_owned());
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::InvalidLanguage {
                track: TrackRef::input(1),
                tag: "en-UK".to_owned(),
                reason: TagError::UnknownRegion("UK".to_owned()),
            }])
        );
    }

    #[test]
    fn validate_rejects_output_equals_input() {
        let info = info(vec![audio(0, None)]);
        let spec = RemuxSpec::keeping_all(&info, "movie.mkv", "movie.mkv");
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::OutputIsInput])
        );

        // case-insensitive where the platform's filesystems are
        if cfg!(any(windows, target_os = "macos")) {
            let spec = RemuxSpec::keeping_all(&info, "Movie.MKV", "movie.mkv");
            assert_eq!(
                spec.validate(&plan_context(&info)),
                Err(vec![SpecError::OutputIsInput])
            );
        }
    }

    #[test]
    fn validate_checks_what_exists_at_the_output() {
        let info = info(vec![audio(0, None)]);
        let dir = std::env::temp_dir().join("remuxkit-spec-output");
        std::fs::create_dir_all(&dir).unwrap();

        // a directory is never a valid output
        let spec = RemuxSpec::keeping_all(&info, "in.mkv", &dir);
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::OutputIsDirectory])
        );

        // a not-yet-existing file is the normal case
        let fresh = dir.join("fresh.mkv");
        let _ = std::fs::remove_file(&fresh);
        let spec = RemuxSpec::keeping_all(&info, "in.mkv", &fresh);
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));

        // an existing file is refused unless overwrite is set
        let existing = dir.join("existing.mkv");
        std::fs::write(&existing, b"precious").unwrap();
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", &existing);
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::OutputExists])
        );
        spec.overwrite = true;
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    #[test]
    fn validate_sees_through_output_aliases_of_the_input() {
        let info = info(vec![audio(0, None)]);
        let dir = std::env::temp_dir().join("remuxkit-spec-alias");
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("input.mkv");
        std::fs::write(&input, b"source").unwrap();

        // a different spelling of the same file, via a `..` hop, that a
        // lexical comparison may not normalize away
        let alias = dir
            .join("..")
            .join(dir.file_name().unwrap())
            .join("input.mkv");
        assert_ne!(
            alias, input,
            "the spellings must differ for this to test anything"
        );

        let mut spec = RemuxSpec::keeping_all(&info, &input, &alias);
        spec.overwrite = true; // even an explicit overwrite must not clobber the input
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::OutputIsInput])
        );
    }

    #[test]
    fn validate_rejects_input_at_staging_path() {
        let info = info(vec![audio(0, None)]);

        let spec = RemuxSpec::keeping_all(&info, "out.mkv.remuxkit-tmp", "out.mkv");
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::InputIsStaging])
        );

        if cfg!(any(windows, target_os = "macos")) {
            let spec = RemuxSpec::keeping_all(&info, "OUT.MKV.REMUXKIT-TMP", "out.mkv");
            assert_eq!(
                spec.validate(&plan_context(&info)),
                Err(vec![SpecError::InputIsStaging])
            );
        }

        // a same-named file elsewhere is fine
        let spec = RemuxSpec::keeping_all(&info, "elsewhere/out.mkv.remuxkit-tmp", "out.mkv");
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    #[test]
    fn validate_in_place_skips_output_checks() {
        let mut probe = info(vec![video(0), audio(1, Some(7))]);
        probe.container.format = Some("matroska,webm".to_owned());

        // output == input would be rejected for a staged job; in place it
        // is meaningless and ignored
        let mut spec = RemuxSpec::keeping_all(&probe, "movie.mkv", "movie.mkv");
        spec.destination = Destination::InPlace;
        spec.tracks[1].forced = Some(true);
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
    }

    #[test]
    fn validate_in_place_needs_changes_an_edit_in_place_can_apply() {
        let mut probe = info(vec![video(0), audio(1, Some(7))]);
        probe.container.format = Some("matroska,webm".to_owned());

        // nothing to change: an in-place no-op is refused
        let mut idle = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        idle.destination = Destination::InPlace;
        assert_eq!(
            idle.validate(&plan_context(&probe)),
            Err(vec![SpecError::InPlaceNothingToDo])
        );

        // dropping a track takes a full remux
        let mut dropping = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        dropping.destination = Destination::InPlace;
        dropping.select_tracks(&[0].map(TrackRef::input)).unwrap();
        assert_eq!(
            dropping.validate(&plan_context(&probe)),
            Err(vec![SpecError::InPlaceNeedsRemux {
                change: "drop audio #1".to_owned()
            }])
        );

        // a metadata edit alongside keeps the remux-only blocker
        let mut mixed = RemuxSpec::keeping_all(&probe, "movie.mkv", "out.mkv");
        mixed.destination = Destination::InPlace;
        mixed.select_tracks(&[1, 0].map(TrackRef::input)).unwrap();
        mixed.tracks[0].forced = Some(true);
        assert_eq!(
            mixed.validate(&plan_context(&probe)),
            Err(vec![SpecError::InPlaceNeedsRemux {
                change: "reorder tracks".to_owned()
            }])
        );
    }

    #[test]
    fn validate_in_place_requires_matroska() {
        let mut mp4 = info(vec![video(0), audio(1, None)]);
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());

        let mut spec = RemuxSpec::keeping_all(&mp4, "movie.mp4", "out.mkv");
        spec.destination = Destination::InPlace;
        spec.tracks[1].forced = Some(true);
        assert_eq!(
            spec.validate(&plan_context(&mp4)),
            Err(vec![SpecError::InPlaceNotMatroska])
        );
    }

    #[test]
    fn validate_detects_staleness() {
        let info = info(vec![video(0), audio(1, Some(7))]);
        let mut spec = RemuxSpec::keeping_all(&info, "in.mkv", "out.mkv");

        // the file changed: the probed UID no longer matches the spec's
        spec.tracks[1].uid = Some(8);
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::UidMismatch {
                track: TrackRef::input(1),
                spec: 8,
                probed: 7,
            }])
        );

        // ...or the track at this id is now a different kind entirely
        spec.tracks[1].uid = Some(7);
        spec.tracks[1].kind = TrackKind::Subtitle;
        assert_eq!(
            spec.validate(&plan_context(&info)),
            Err(vec![SpecError::KindMismatch {
                track: TrackRef::input(1),
                spec: TrackKind::Subtitle,
                probed: TrackKind::Audio,
            }])
        );

        // a selection without a UID (non-Matroska source) is not stale
        spec.tracks[1].kind = TrackKind::Audio;
        spec.tracks[1].uid = None;
        assert_eq!(spec.validate(&plan_context(&info)), Ok(()));
    }

    /// The input (video 0, audio 1) with `extra.mkv` (audio 0 with UID 9,
    /// subtitle 1) borrowed whole
    fn with_extra() -> (PlanContext, RemuxSpec) {
        let input = info(vec![video(0), audio(1, None)]);
        let extra = info(vec![audio(0, Some(9)), subtitle(1)]);
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        spec.extras.push("extra.mkv".into());
        spec.tracks.extend(
            extra
                .tracks
                .iter()
                .filter_map(|t| TrackSelection::keeping_from(1, t)),
        );
        let context = PlanContext {
            sources: vec![input, extra],
            ..PlanContext::default()
        };
        (context, spec)
    }

    #[test]
    fn tracks_are_addressed_per_source() {
        let (context, spec) = with_extra();
        assert_eq!(spec.validate(&context), Ok(()), "1 and 1:1 differ");
        assert_eq!(
            spec.sources().collect::<Vec<_>>(),
            [Path::new("in.mkv"), Path::new("extra.mkv")]
        );
        assert_eq!(spec.source_path(1), Some(Path::new("extra.mkv")));
        assert_eq!(spec.source_path(2), None);
        let refs: Vec<TrackRef> = spec.tracks.iter().map(TrackSelection::track_ref).collect();
        assert_eq!(
            refs,
            [
                TrackRef::input(0),
                TrackRef::input(1),
                TrackRef::new(1, 0),
                TrackRef::new(1, 1),
            ]
        );

        // the extra changed since probing, a track it does not have, and
        // a file the spec does not list
        let mut broken = spec.clone();
        broken.tracks[2].uid = Some(8);
        broken.tracks[3].id = 5;
        broken.tracks.push(TrackSelection {
            source: 2,
            ..spec.tracks[3].clone()
        });
        assert_eq!(
            broken.validate(&context),
            Err(vec![
                SpecError::UidMismatch {
                    track: TrackRef::new(1, 0),
                    spec: 8,
                    probed: 9,
                },
                SpecError::UnknownTrack {
                    track: TrackRef::new(1, 5)
                },
                SpecError::UnknownSource {
                    track: TrackRef::new(2, 1)
                },
            ])
        );

        // the output may not be any of the sources
        let mut clobbering = spec.clone();
        clobbering.destination = Destination::new_file("extra.mkv");
        assert_eq!(
            clobbering.validate(&context),
            Err(vec![SpecError::OutputIsInput])
        );
    }

    #[test]
    fn an_unreferenced_extra_does_not_block_its_own_path() {
        // nothing borrows from the extra any more: `prune_extras` would
        // shed it at run, so its path is a fine output
        let (context, mut spec) = with_extra();
        spec.tracks.retain(|t| t.source == 0);
        spec.destination = Destination::new_file("extra.mkv");
        assert_eq!(spec.validate(&context), Ok(()));

        // still borrowed, still blocked
        let (context, mut spec) = with_extra();
        spec.destination = Destination::new_file("extra.mkv");
        assert_eq!(spec.validate(&context), Err(vec![SpecError::OutputIsInput]));
    }

    /// `track` of a Matroska file, with `codec_id` and its entry's number
    fn coded(mut track: Track, codec_id: &str) -> Track {
        let common = track.common_mut().unwrap();
        common.codec_id = Some(codec_id.to_owned());
        common.number = Some(u64::from(common.index) + 1);
        track
    }

    /// A Matroska input: HEVC video 0, AC-3 audio 1, SRT subtitle 2
    fn matroska() -> MediaInfo {
        let mut probe = info(vec![
            coded(video(0), "V_MPEGH/ISO/HEVC"),
            coded(audio(1, Some(7)), "A_AC3"),
            coded(subtitle(2), "S_TEXT/UTF8"),
        ]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe
    }

    #[test]
    fn untouched_only_extracts() {
        let probe = matroska();
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
        assert!(!spec.destination.writes_container());
        assert_eq!(spec.target(), Path::new("in.mkv"));

        // an edit has nowhere to go
        spec.tracks[2].forced = Some(true);
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::UntouchedWithEdits])
        );

        // and without extractions there is no job
        spec.tracks[2].forced = None;
        spec.extracts.clear();
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::UntouchedNothingToDo])
        );
    }

    #[test]
    fn extractions_name_probed_matroska_tracks_with_a_format() {
        let mut probe = matroska();
        probe.tracks.push(coded(subtitle(3), "S_DVBSUB"));
        probe.tracks.push(coded(audio(4, None), "A_TTA1"));
        let mut bzlib = coded(subtitle(5), "S_TEXT/UTF8");
        bzlib.common_mut().unwrap().content_encodings = vec![
            crate::probe::TrackEncoding {
                kind: 0,
                algorithm: 3,
            },
            crate::probe::TrackEncoding {
                kind: 0,
                algorithm: 1,
            },
        ];
        probe.tracks.push(bzlib);
        let mut encrypted = coded(subtitle(6), "S_TEXT/UTF8");
        encrypted.common_mut().unwrap().content_encodings = vec![crate::probe::TrackEncoding {
            kind: 1,
            algorithm: 0,
        }];
        probe.tracks.push(encrypted);
        let mut hybrid = coded(audio(7, None), "A_WAVPACK4");
        hybrid.common_mut().unwrap().block_additions = true;
        probe.tracks.push(hybrid);
        // an entry that repeats an earlier TrackNumber gets none
        let mut repeated = coded(video(8), "V_MPEGH/ISO/HEVC");
        repeated.common_mut().unwrap().number = None;
        probe.tracks.push(repeated);
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "in.ac3"),
            Extraction::track(TrackRef::input(1), "again.ac3"),
            Extraction::track(TrackRef::input(9), "nine.bin"),
            Extraction::track(TrackRef::input(3), "in.dvb"),
            Extraction::track(TrackRef::input(4), "in.tta"),
            Extraction::track(TrackRef::input(5), "in.srt"),
            Extraction::track(TrackRef::input(6), "in.6.srt"),
            Extraction::track(TrackRef::input(7), "in.wv"),
            Extraction::track(TrackRef::input(8), "in.hevc"),
        ];
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::DuplicateExtraction {
                    subject: ExtractRef::Track(TrackRef::input(1))
                },
                SpecError::UnknownTrack {
                    track: TrackRef::input(9)
                },
                SpecError::ExtractUnsupported {
                    track: TrackRef::input(3),
                    codec_id: "S_DVBSUB".to_owned(),
                },
                SpecError::ExtractRefused {
                    track: TrackRef::input(4),
                    format: "TTA",
                },
                SpecError::ExtractEncoded {
                    track: TrackRef::input(5),
                    reason: "is compressed with bzlib".to_owned(),
                },
                SpecError::ExtractEncoded {
                    track: TrackRef::input(6),
                    reason: "is encrypted".to_owned(),
                },
                SpecError::ExtractRefused {
                    track: TrackRef::input(7),
                    format: "hybrid WavPack",
                },
                SpecError::ExtractUnnumbered {
                    track: TrackRef::input(8)
                },
            ])
        );

        // a track the container leaves out is still extracted
        let mut excluded = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        excluded.select_tracks(&[0].map(TrackRef::input)).unwrap();
        excluded
            .extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(excluded.validate(&plan_context(&probe)), Ok(()));

        // the extraction reads Matroska only
        let mp4 = crate::testing::info(vec![video(0), audio(1, None)]);
        let mut spec = RemuxSpec::keeping_all_to(&mp4, "in.mp4", Destination::Untouched);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.aac"));
        assert_eq!(
            spec.validate(&plan_context(&mp4)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Track(TrackRef::input(1))
            }])
        );
    }

    #[test]
    fn attachment_extractions_name_the_inputs_attachments() {
        let mut probe = matroska();
        probe.attachments.push(attachment(1));
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        spec.extracts = vec![
            Extraction::attachment(1, "cover.jpg"),
            Extraction::attachment(1, "again.jpg"),
            Extraction::attachment(9, "nine.bin"),
        ];
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::DuplicateExtraction {
                    subject: ExtractRef::Attachment(1)
                },
                SpecError::UnknownAttachment { id: 9 },
            ])
        );

        spec.extracts.truncate(1);
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
        assert_eq!(spec.extracts[0].source(), 0);

        // an MP4's covers are its attachments
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
        probe.container.format = Some("mpegts".to_owned());
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Attachment(1)
            }])
        );
    }

    #[test]
    fn extraction_paths_are_the_jobs_alone() {
        let probe = matroska();
        let base = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");

        // the output and a source are taken
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(0), "out.mkv"),
            Extraction::track(TrackRef::input(1), "in.mkv"),
        ];
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::ExtractPathClash {
                    path: "out.mkv".into()
                },
                SpecError::ExtractPathClash {
                    path: "in.mkv".into()
                },
            ])
        );

        // of two extractions to one file, the second is at fault
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "x.ac3"),
            Extraction::track(TrackRef::input(2), "x.ac3"),
        ];
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractPathClash {
                path: "x.ac3".into()
            }])
        );

        // VobSub's twin is a path of the job too, whatever the path's
        // extension; another codec's `.idx` has none
        let mut vobsub = probe.clone();
        vobsub.tracks.push(coded(subtitle(3), "S_VOBSUB"));
        let mut spec = base.clone();
        spec.extracts = vec![
            Extraction::track(TrackRef::input(3), "x.bin"),
            Extraction::track(TrackRef::input(2), "x.sub"),
        ];
        assert_eq!(
            spec.extracts[0].files(&spec, from_ref(&vobsub)),
            [PathBuf::from("x.idx"), PathBuf::from("x.sub")]
        );
        assert_eq!(
            spec.validate(&plan_context(&vobsub)),
            Err(vec![SpecError::ExtractPathClash {
                path: "x.sub".into()
            }])
        );
        spec.extracts = vec![
            Extraction::track(TrackRef::input(1), "x.idx"),
            Extraction::track(TrackRef::input(2), "x.sub"),
        ];
        assert_eq!(spec.validate(&plan_context(&vobsub)), Ok(()));

        // what exists at the path is precious unless overwrite says otherwise
        let dir = std::env::temp_dir().join("remuxkit-spec-extract");
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.ac3");
        std::fs::write(&existing, b"precious").unwrap();
        let mut spec = base.clone();
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), &existing));
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractExists {
                path: existing.clone()
            }])
        );
        spec.overwrite = true;
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));

        // a directory is never a file to write, consent or not
        spec.extracts = vec![Extraction::track(TrackRef::input(1), &dir)];
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractIsDirectory { path: dir.clone() }])
        );

        // a twin that exists is as precious as the file itself
        let twin = dir.join("subs.sub");
        std::fs::write(&twin, b"precious").unwrap();
        let mut spec = base.clone();
        spec.extracts
            .push(Extraction::track(TrackRef::input(3), dir.join("subs.idx")));
        assert_eq!(
            spec.validate(&plan_context(&vobsub)),
            Err(vec![SpecError::ExtractExists { path: twin.clone() }])
        );
        let _ = std::fs::remove_file(twin);
    }

    #[test]
    fn extract_only_on_a_new_file_still_copies() {
        let probe = matroska();
        let dir = std::env::temp_dir().join("remuxkit-spec-extract");
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("existing.mkv");
        std::fs::write(&existing, b"precious").unwrap();

        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", &existing);
        spec.extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::OutputExists])
        );
    }

    #[test]
    fn an_extraction_keeps_its_extra() {
        let input = info(vec![video(0)]);
        let extra = matroska();
        let mut spec = RemuxSpec::keeping_all(&input, "in.mkv", "out.mkv");
        assert_eq!(spec.add_extra("extra.mkv".into(), &extra), Some(1));
        assert_eq!(spec.add_extra("more.mkv".into(), &extra), Some(2));
        spec.extracts
            .push(Extraction::track(TrackRef::new(1, 1), "extra.ac3"));
        spec.tracks.retain(|t| t.source != 1);

        // the extraction reads the extra: its path is no output
        assert_eq!(spec.read_sources().count(), 3);
        let mut clobbering = spec.clone();
        clobbering.destination = Destination::new_file("extra.mkv");
        assert_eq!(
            clobbering.validate(&PlanContext {
                sources: vec![input.clone(), extra.clone(), extra.clone()],
                ..PlanContext::default()
            }),
            Err(vec![SpecError::OutputIsInput])
        );

        spec.prune_extras();
        assert_eq!(
            spec.extras,
            [PathBuf::from("extra.mkv"), PathBuf::from("more.mkv")]
        );

        // once the extraction goes, the extra goes and the next moves up
        spec.extracts = vec![Extraction::track(TrackRef::new(2, 1), "more.ac3")];
        spec.prune_extras();
        assert_eq!(spec.extras, [PathBuf::from("more.mkv")]);
        assert_eq!(
            spec.extracts,
            [Extraction::track(TrackRef::new(1, 1), "more.ac3")]
        );
        assert_eq!(
            spec.validate(&PlanContext {
                sources: vec![input, extra],
                ..PlanContext::default()
            }),
            Ok(())
        );
    }

    /// Video 0, audio 1 (default, `eng`/`en-US`, "Surround"), audio 2
    /// (`ger`, 1.5 MB), subtitle 3
    fn sample() -> MediaInfo {
        let mut a1 = crate::testing::audio(1);
        let mut a2 = crate::testing::audio(2);
        {
            let c1 = a1.common_mut().unwrap();
            c1.default = true;
            c1.language = Some("eng".to_owned());
            c1.language_ietf = Some("en-US".to_owned());
            c1.title = Some("Surround".to_owned());
            let c2 = a2.common_mut().unwrap();
            c2.language = Some("ger".to_owned());
            c2.size_bytes = Some(1_500_000);
        }
        let mut probe = info(vec![video(0), a1, a2, subtitle(3)]);
        probe.container.title = Some("Film".to_owned());
        probe
    }

    fn spec(probe: &MediaInfo) -> RemuxSpec {
        RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv")
    }

    #[test]
    fn in_place_possible_needs_matroska_and_quick_changes() {
        let mut probe = sample();
        probe.container.format = Some("matroska,webm".to_owned());
        probe.attachments.push(attachment(1));

        // no changes: nothing to apply
        assert!(!spec(&probe).in_place_possible(&plan_context(&probe)));

        // a metadata edit qualifies
        let mut s = spec(&probe);
        s.tracks[1].forced = Some(true);
        assert!(s.in_place_possible(&plan_context(&probe)));

        // so does an attachment swap
        let mut s = spec(&probe);
        s.attachments = vec![AttachmentSelection::Attach {
            path: "cover.png".into(),
            name: None,
        }];
        assert!(s.in_place_possible(&plan_context(&probe)));

        // a drop alongside poisons the whole set
        s.select_tracks(&[0, 1, 3].map(TrackRef::input)).unwrap();
        assert!(!s.in_place_possible(&plan_context(&probe)));

        // never for a non-Matroska source
        let mut mp4 = sample();
        mp4.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let mut s = spec(&mp4);
        s.tracks[1].forced = Some(true);
        assert!(!s.in_place_possible(&plan_context(&mp4)));
    }

    #[test]
    fn an_extraction_is_not_an_in_place_change() {
        let mut probe = sample();
        probe.container.format = Some("matroska,webm".to_owned());
        let mut s = spec(&probe);
        s.destination = Destination::InPlace;
        s.extracts
            .push(Extraction::track(TrackRef::input(1), "in.ac3"));
        assert_eq!(
            in_place_blockers(&s, &plan_context(&probe)),
            vec![SpecError::InPlaceNothingToDo]
        );

        // beside a metadata edit it is an ordinary two-step job
        s.tracks[1].forced = Some(true);
        assert!(s.in_place_possible(&plan_context(&probe)));
    }

    /// `matroska()` with its video declaring Dolby Vision `profile`, the
    /// RPUs in the frames
    fn dolby_vision(profile: DvProfile) -> MediaInfo {
        let mut probe = matroska();
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video.hdr = HdrFormat::DolbyVision(profile);
        video.dovi = Some(DoviInfo {
            profile: 7,
            level: 6,
            rpu_present: true,
            el_present: true,
            bl_present: true,
            compat_id: 0,
        });
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            ..Default::default()
        });
        video.rpu = Some(rpu(profile));
        probe
    }

    /// `dolby_vision` of 10.1 with its video coded as AV1, on a PQ picture
    /// with BT.2020 primaries and matrix. Its first frame carries HDR10+ too
    fn av1_dolby_vision() -> MediaInfo {
        let mut probe = as_av1(dolby_vision(DvProfile::P10 { compat_id: 1 }));
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video.color.primaries = Some("bt2020".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        video.color.transfer = Some("smpte2084".to_owned());
        video.bitstream = Some(BitstreamInfo {
            dv_rpu: true,
            hdr10plus: true,
            ..Default::default()
        });
        probe
    }

    /// What dovi_tool would read from a stream of `profile`
    fn rpu(profile: DvProfile) -> RpuInfo {
        let number = profile.said_by_rpus().number();
        RpuInfo {
            profile: number,
            enhancement: (number == 7).then_some(Enhancement::Mel),
            dm_version: 1,
            active_area: None,
            level6: None,
            mapped: true,
            el_units: false,
            rpus_in_access_unit: 1,
        }
    }

    fn to_dv81(track: TrackRef) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        }
    }

    #[test]
    fn a_transform_passes_on_a_kept_or_extracted_track() {
        let probe = dolby_vision(DvProfile::P7);
        let video = TrackRef::input(0);

        // kept
        let mut kept = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        kept.transforms.push(to_dv81(video));
        assert_eq!(kept.validate(&plan_context(&probe)), Ok(()));

        // kept and extracted
        kept.extracts.push(Extraction::track(video, "in.hevc"));
        assert_eq!(kept.validate(&plan_context(&probe)), Ok(()));

        // extracted only, beside a container without it
        let mut extracted = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        extracted.select_tracks(&[TrackRef::input(1)]).unwrap();
        extracted.extracts.push(Extraction::track(video, "in.hevc"));
        extracted.transforms.push(to_dv81(video));
        assert_eq!(extracted.validate(&plan_context(&probe)), Ok(()));

        // extracted only, no container at all
        let mut untouched = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::Untouched);
        untouched.extracts.push(Extraction::track(video, "in.hevc"));
        untouched.transforms.push(to_dv81(video));
        assert_eq!(untouched.validate(&plan_context(&probe)), Ok(()));
    }

    #[test]
    fn a_track_with_encoded_frames_takes_no_pass() {
        let mut probe = dolby_vision(DvProfile::P7);
        let common = probe.tracks[0].common_mut().unwrap();
        common.content_encoding_algorithms = Some("3".to_owned());
        let video = TrackRef::input(0);
        let encoded = Err(vec![SpecError::EncodedFrames { track: video }]);

        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Ok(()),
            "a remux keeps the track"
        );
        spec.transforms.push(to_dv81(video));
        assert_eq!(spec.validate(&plan_context(&probe)), encoded);

        // one error for the track, however many passes would read it
        spec.extracts.push(Extraction::rpu(video, "in.rpu.bin"));
        assert_eq!(spec.validate(&plan_context(&probe)), encoded);
        spec.transforms.clear();
        assert_eq!(spec.validate(&plan_context(&probe)), encoded);
    }

    #[test]
    fn in_place_keeps_its_own_track_so_a_transform_needs_an_extraction_or_a_remux() {
        let probe = dolby_vision(DvProfile::P7);
        let video = TrackRef::input(0);
        let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);
        spec.transforms.push(to_dv81(video));
        let needs_remux = SpecError::InPlaceNeedsRemux {
            change: "video #0 Dolby Vision: P7 → P8.1".to_owned(),
        };
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![needs_remux.clone()]),
            "the one blocker, not also nothing to do"
        );
        assert!(!spec.in_place_possible(&plan_context(&probe)));

        spec.tracks[1].forced = Some(true);
        assert_eq!(spec.validate(&plan_context(&probe)), Err(vec![needs_remux]));

        // its extraction carries the result beside the in-place edit
        spec.extracts.push(Extraction::track(video, "in.hevc"));
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
        assert!(spec.in_place_possible(&plan_context(&probe)));
    }

    #[test]
    fn a_transform_is_one_per_track_and_asks_for_something() {
        let probe = dolby_vision(DvProfile::P7);
        let video = TrackRef::input(0);

        let mut twice = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        twice.transforms.push(to_dv81(video));
        twice.transforms.push(to_dv81(video));
        assert_eq!(
            twice.validate(&plan_context(&probe)),
            Err(vec![SpecError::DuplicateTransform { track: video }])
        );

        let mut empty = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        empty.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents::default()),
        });
        assert_eq!(
            empty.validate(&plan_context(&probe)),
            Err(vec![SpecError::TransformEmpty { track: video }])
        );
    }

    #[test]
    fn a_transform_names_a_carried_track_of_its_kind() {
        let probe = dolby_vision(DvProfile::P7);
        let video = TrackRef::input(0);

        // neither kept nor extracted
        let mut unused = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        unused.select_tracks(&[TrackRef::input(1)]).unwrap();
        unused.transforms.push(to_dv81(video));
        assert_eq!(
            unused.validate(&plan_context(&probe)),
            Err(vec![SpecError::TransformUnused { track: video }])
        );

        // an RPU extraction carries the Dolby Vision intent. An HDR10+
        // extraction does not
        let mut carried = unused.clone();
        carried.extracts = vec![Extraction::rpu(video, "in.rpu.bin")];
        assert_eq!(carried.validate(&plan_context(&probe)), Ok(()));
        carried.extracts = vec![Extraction::hdr10plus(video, "in.hdr10plus.json")];
        let errors = carried.validate(&plan_context(&probe)).unwrap_err();
        assert!(
            errors.contains(&SpecError::TransformUnused { track: video }),
            "got: {errors:?}"
        );

        // a video intent on the audio track
        let mut audio = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        audio.transforms.push(to_dv81(TrackRef::input(1)));
        assert_eq!(
            audio.validate(&plan_context(&probe)),
            Err(vec![SpecError::TransformKind {
                track: TrackRef::input(1),
                kind: TrackKind::Video,
            }])
        );

        // tracks and sources the probes do not have
        let mut unknown = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        unknown.transforms.push(to_dv81(TrackRef::input(9)));
        unknown.transforms.push(to_dv81(TrackRef::new(1, 0)));
        assert_eq!(
            unknown.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::UnknownTrack {
                    track: TrackRef::input(9)
                },
                SpecError::UnknownSource {
                    track: TrackRef::new(1, 0)
                },
            ])
        );
    }

    #[test]
    fn dolby_vision_needs_a_matroska_source_with_rpus_and_an_offered_target() {
        let video = TrackRef::input(0);
        let with_transform = |probe: &MediaInfo| {
            let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
            spec.transforms.push(to_dv81(video));
            spec.validate(&plan_context(probe))
        };

        // a transport stream of the picture alone
        let mut ts = dolby_vision(DvProfile::P7);
        ts.container.format = Some("mpegts".to_owned());
        ts.tracks.truncate(1);
        ts.tracks[0].common_mut().unwrap().codec = "hevc".to_owned();
        assert_eq!(
            with_transform(&ts),
            Err(vec![SpecError::TransformContainerUnread { track: video }])
        );
        // the pane's offers ask the same gate; an audio track has only its
        // encode and its sync
        let p7 = dolby_vision(DvProfile::P7);
        let without_the_encode = |probe: &MediaInfo| {
            let mut offered = offers(video, probe);
            offered.retain(|offer| !matches!(offer, Offer::VideoEncode { .. }));

            offered
        };
        assert_eq!(
            without_the_encode(&p7),
            [Offer::DolbyVision {
                targets: vec![
                    DvTarget::Profile81,
                    DvTarget::Profile81Mapped,
                    DvTarget::Removed,
                    DvTarget::Keep
                ],
                takes_rpu_file: false,
                generate: false,
                measurable: false,
            }]
        );
        assert!(matches!(
            offers(TrackRef::input(1), &p7)[..],
            [
                Offer::AudioEncode { .. },
                Offer::TrackSync {
                    kind: TrackKind::Audio
                }
            ]
        ));
        assert!(without_the_encode(&ts).is_empty());
        assert!(without_the_encode(&matroska()).is_empty());

        // profile 8.1 has no 8.1 to become. Its RPUs are mapped, and the
        // refusal names them so
        let already = dolby_vision(DvProfile::P8 { compat_id: 1 });
        assert_eq!(
            with_transform(&already),
            Err(vec![SpecError::DolbyVisionAlready81 {
                track: video,
                kept: KeptRpus {
                    profile: DvProfile::P8 { compat_id: 1 },
                    mapped: true,
                },
            }])
        );
        assert_eq!(
            with_transform(&matroska()),
            Err(vec![SpecError::NotDolbyVision {
                track: video,
                found: HdrFormat::Sdr,
            }])
        );

        // a record with nothing behind it has nothing to convert
        let mut hollow = dolby_vision(DvProfile::P7);
        let Track::Video(track) = &mut hollow.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        track.bitstream.as_mut().unwrap().dv_rpu = false;
        track.rpu = None;
        assert_eq!(
            with_transform(&hollow),
            Err(vec![SpecError::DolbyVisionWithoutRpu { track: video }])
        );

        // RPUs in the frames that dovi_tool could not read
        let mut unread = dolby_vision(DvProfile::P7);
        let Track::Video(track) = &mut unread.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        track.rpu = None;
        assert_eq!(
            with_transform(&unread),
            Err(vec![SpecError::DolbyVisionRpuUnread { track: video }])
        );
        assert!(without_the_encode(&unread).is_empty());
    }

    #[test]
    fn a_converted_track_of_a_bare_stream_can_be_extracted() {
        let track = TrackRef::input(0);
        let mut probe = info(vec![coded(video(0), "V_MPEGH/ISO/HEVC")]);
        probe.container.format = Some("hevc".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video.common.codec = "hevc".to_owned();
        video.hdr = HdrFormat::DolbyVision(DvProfile::P7);
        video.rpu = Some(rpu(DvProfile::P7));

        // the extraction reads no bare stream, but the last pass writes the file
        let mut spec = RemuxSpec::keeping_all(&probe, "in.hevc", "out.mkv");
        spec.extracts.push(Extraction::track(track, "conv.hevc"));
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Track(track),
            }])
        );
        spec.transforms.push(to_dv81(track));
        assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
    }

    #[test]
    fn a_bare_hevc_stream_kept_in_webm_is_refused_by_its_codec() {
        // the probe gives a bare stream's track no codec id
        let mut probe = info(vec![video(0)]);
        probe.container.format = Some("hevc".to_owned());
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video.common.codec = "hevc".to_owned();
        let validated = |output: &str| {
            let spec = RemuxSpec::keeping_all(&probe, "in.hevc", output);
            spec.validate(&plan_context(&probe))
        };

        let refused = SpecError::NotInWebm {
            track: TrackRef::input(0),
            codec: "hevc".to_owned(),
        };
        assert_eq!(validated("out.webm"), Err(vec![refused]));
        assert_eq!(validated("out.mkv"), Ok(()));
    }

    /// A track of a file that is no Matroska file has no codec id. A WebM
    /// file holds VP8, VP9, AV1, Vorbis and Opus alone (the WebM
    /// guidelines). So a track of another codec is refused for a `.webm`
    /// output by the name of its codec, before anything runs
    #[test]
    fn a_track_without_a_codec_id_is_refused_in_webm_by_the_name_of_its_codec() {
        let not_in_webm = |codec: &str, output: &str| {
            let mut probe = info(vec![audio(0, None)]);
            probe.container.format = Some("ogg".to_owned());
            probe.tracks[0].common_mut().unwrap().codec = codec.to_owned();
            let spec = RemuxSpec::keeping_all(&probe, "in.ogg", output);
            let errors = spec.validate(&plan_context(&probe)).err();

            (errors.into_iter().flatten())
                .find(|error| matches!(error, SpecError::NotInWebm { .. }))
        };

        let refused = SpecError::NotInWebm {
            track: TrackRef::input(0),
            codec: "flac".to_owned(),
        };
        assert_eq!(not_in_webm("flac", "out.webm"), Some(refused));
        assert_eq!(not_in_webm("flac", "out.mkv"), None);
        for held in ["vorbis", "opus"] {
            assert_eq!(not_in_webm(held, "out.webm"), None, "{held}");
        }
    }

    /// The reader names the codec of a fragmented MP4 file's track apart
    /// from the rest of what the plan reads. A track of a codec that WebM
    /// does not hold is refused for a `.webm` output by it, before
    /// anything runs
    #[test]
    fn a_fragmented_mp4_track_is_refused_in_webm_by_its_codec() {
        use crate::probe::{FragmentedTrack, Mp4Answer};
        use crate::testing::mp4_extraction_facts;

        let mut probe = info(vec![audio(0, None), audio(1, None)]);
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        probe.container.mp4_fragmented = true;
        for (track, codec_id) in probe.tracks.iter_mut().zip(["A_AC3", "A_OPUS"]) {
            let common = track.common_mut().unwrap();
            common.codec_id = None;
            common.fragmented = Some(FragmentedTrack {
                track_id: common.index + 1,
                codec_id: Some(codec_id),
                facts: mp4_extraction_facts(Mp4Answer::Served),
            });
        }
        let spec = RemuxSpec::keeping_all(&probe, "in.mp4", "out.webm");

        let refused = SpecError::NotInWebm {
            track: TrackRef::input(0),
            codec: probe.track(0).unwrap().1.codec.clone(),
        };
        assert_eq!(spec.validate(&plan_context(&probe)), Err(vec![refused]));
    }

    /// WebM has no ContentCompression. remuxkit undoes zlib and header
    /// stripping, so such a track goes into a WebM file plain. A track it
    /// keeps as it is stored is refused by what it is, where a Matroska
    /// output takes it with a warning
    #[test]
    fn a_track_that_stays_compressed_is_refused_in_webm() {
        use crate::probe::TrackEncoding;
        let stored_under = |algorithm: u64| {
            let mut track = coded(video(0), "V_VP9");
            let common = track.common_mut().unwrap();
            common.content_encodings = vec![TrackEncoding { kind: 0, algorithm }];
            let mut probe = info(vec![track]);
            probe.container.format = Some("matroska,webm".to_owned());
            probe
        };
        let validated = |probe: &MediaInfo, output: &str| {
            let spec = RemuxSpec::keeping_all(probe, "in.mkv", output);
            spec.validate(&plan_context(probe))
        };

        let bzlib = stored_under(1);
        let refused = SpecError::CompressedInWebm {
            track: TrackRef::input(0),
            encoding: "is compressed with bzlib".to_owned(),
        };
        assert_eq!(
            refused.to_string(),
            "track 0 is compressed with bzlib, which a WebM file does not hold"
        );
        assert_eq!(validated(&bzlib, "out.webm"), Err(vec![refused]));
        assert_eq!(validated(&bzlib, "out.mkv"), Ok(()));
        // zlib, and header stripping
        assert_eq!(validated(&stored_under(0), "out.webm"), Ok(()));
        assert_eq!(validated(&stored_under(3), "out.webm"), Ok(()));
        // an encrypted track is WebM's own, and is none of this rule's
        let mut encrypted = stored_under(0);
        let common = encrypted.tracks[0].common_mut().unwrap();
        common.content_encodings = vec![TrackEncoding {
            kind: 1,
            algorithm: 0,
        }];
        assert_eq!(validated(&encrypted, "out.webm"), Ok(()));
    }

    #[test]
    fn a_bare_hevc_stream_is_a_source_when_its_rpu_says_profile_7() {
        let track = TrackRef::input(0);
        let bare = |profile: Option<DvProfile>| {
            let mut probe = info(vec![coded(video(0), "V_MPEGH/ISO/HEVC")]);
            probe.container.format = Some("hevc".to_owned());
            // no DOVI record on a bare stream: the RPU is all there is
            let Track::Video(video) = &mut probe.tracks[0] else {
                unreachable!("track 0 is the video");
            };
            video.common.codec = "hevc".to_owned();
            video.hdr = profile.map_or(HdrFormat::Hdr10, HdrFormat::DolbyVision);
            video.rpu = profile.map(rpu);
            let mut spec = RemuxSpec::keeping_all(&probe, "in.hevc", "out.mkv");
            spec.transforms.push(to_dv81(track));
            spec.validate(&plan_context(&probe))
        };

        assert_eq!(bare(Some(DvProfile::P7)), Ok(()));
        assert_eq!(
            bare(None),
            Err(vec![SpecError::NotDolbyVision {
                track,
                found: HdrFormat::Hdr10,
            }])
        );
    }

    #[test]
    fn the_target_and_the_edits_are_gated_on_the_rpu() {
        // a MEL source, CM v2.9, 1920 by 1080
        let probe = dolby_vision(DvProfile::P7);
        let video = TrackRef::input(0);
        let with = |dv: DolbyVision| {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            spec.transforms.push(TrackTransform {
                track: video,
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(dv),
                    hdr10plus: None,
                    encode: None,
                }),
            });
            spec.validate(&plan_context(&probe))
        };
        let target = |target| DolbyVision {
            target,
            ..DolbyVision::default()
        };
        let unavailable = |target| {
            Err(vec![SpecError::DolbyVisionTargetUnavailable {
                track: video,
                target,
                allowed: vec![
                    DvTarget::Profile81,
                    DvTarget::Profile81Mapped,
                    DvTarget::Removed,
                    DvTarget::Keep,
                ],
                codec: Some(VideoCodec::Hevc),
                kept: None,
            }])
        };

        assert_eq!(with(target(DvTarget::Profile81Mapped)), Ok(()));
        assert_eq!(with(target(DvTarget::Removed)), Ok(()));
        // MEL to MEL, and 8.4 off a PQ layer
        assert_eq!(with(target(DvTarget::Mel)), unavailable(DvTarget::Mel));
        assert_eq!(
            with(target(DvTarget::Profile84)),
            unavailable(DvTarget::Profile84)
        );
        // Keep alone changes nothing
        assert_eq!(
            with(target(DvTarget::Keep)),
            Err(vec![SpecError::DolbyVisionChangesNothing { track: video }])
        );
        let edit = |active_area| DolbyVision {
            active_area: Some(active_area),
            ..DolbyVision::default()
        };
        assert_eq!(with(edit(ActiveArea::Crop)), Ok(()));
        assert_eq!(
            with(DolbyVision {
                target: DvTarget::Removed,
                ..edit(ActiveArea::Crop)
            }),
            Err(vec![SpecError::DolbyVisionRemovedExclusive {
                track: video
            }])
        );
        let wide = ActiveArea::Offsets {
            left: 1000,
            right: 920,
            top: 0,
            bottom: 0,
        };
        assert_eq!(
            with(edit(wide)),
            Err(vec![SpecError::ActiveAreaExceedsFrame { track: video }])
        );
        let fits = ActiveArea::Offsets {
            left: 0,
            right: 0,
            top: 138,
            bottom: 138,
        };
        assert_eq!(with(edit(fits)), Ok(()));
        assert_eq!(
            with(DolbyVision {
                cm_version: Some(CmVersion::V29),
                ..DolbyVision::default()
            }),
            Err(vec![SpecError::DolbyVisionCmAlready { track: video }])
        );

        // HDR10+ needs the metadata in the frames
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: Some(Hdr10Plus::Drop),
                encode: None,
            }),
        });
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::NoHdr10Plus { track: video }])
        );
        let mut plus = probe.clone();
        let Track::Video(v) = &mut plus.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.bitstream.as_mut().unwrap().hdr10plus = true;
        assert_eq!(spec.validate(&plan_context(&plus)), Ok(()));
    }

    fn synced(track: TrackRef, sync: TrackSync) -> TrackTransform {
        TrackTransform {
            track,
            intents: Intents::Subtitle(SubtitleIntents { sync: Some(sync) }),
        }
    }

    fn shift(shift_ms: i64) -> TrackSync {
        TrackSync {
            shift_ms,
            stretch: None,
        }
    }

    #[test]
    fn a_sync_needs_a_container_written_anew_to_carry_it() {
        let probe = matroska();
        let subtitle = TrackRef::input(2);

        // kept: the remux applies it as it writes the track
        let mut kept = spec(&probe);
        kept.transforms.push(synced(subtitle, shift(-1500)));
        assert_eq!(kept.validate(&plan_context(&probe)), Ok(()));

        // extracted as well: the extraction carries the source's own
        // timestamps, but the output still carries the sync
        kept.extracts.push(Extraction::track(subtitle, "subs.srt"));
        assert_eq!(kept.validate(&plan_context(&probe)), Ok(()));

        // extracted only: the extraction copies the timestamps as they are,
        // so nothing would apply the shift
        let mut extracted = spec(&probe);
        extracted.select_tracks(&[TrackRef::input(0)]).unwrap();
        extracted
            .extracts
            .push(Extraction::track(subtitle, "subs.srt"));
        extracted.transforms.push(synced(subtitle, shift(250)));
        assert_eq!(
            extracted.validate(&plan_context(&probe)),
            Err(vec![SpecError::SyncNotCarried { track: subtitle }])
        );

        // an edit in place rewrites headers, never timestamps, so the sync
        // is named as the change that needs the remux
        let mut in_place = RemuxSpec::keeping_all_to(&probe, "in.mkv", Destination::InPlace);
        in_place.transforms.push(synced(subtitle, shift(250)));
        assert_eq!(
            in_place.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::InPlaceNeedsRemux {
                    change: "subtitle #2 sync: +250 ms".to_owned(),
                },
                SpecError::SyncNotCarried { track: subtitle },
            ])
        );

        // a borrowed track is no different: extracted and left out of the
        // output, its extraction carries the extra's own timestamps
        let extra = matroska();
        let mut borrowed = spec(&probe);
        let source = borrowed.add_extra("other.mkv".into(), &extra).unwrap();
        let from_extra = TrackRef::new(source, 2);
        borrowed.tracks.retain(|t| t.source == 0);
        borrowed
            .extracts
            .push(Extraction::track(from_extra, "subs.srt"));
        borrowed.transforms.push(synced(from_extra, shift(250)));
        assert_eq!(
            borrowed.validate(&PlanContext {
                sources: vec![probe.clone(), extra.clone()],
                ..PlanContext::default()
            }),
            Err(vec![SpecError::SyncNotCarried { track: from_extra }])
        );

        // kept from the extra as well, and the output carries the sync
        let mut kept_extra = spec(&probe);
        kept_extra.add_extra("other.mkv".into(), &extra).unwrap();
        kept_extra
            .extracts
            .push(Extraction::track(from_extra, "subs.srt"));
        kept_extra.transforms.push(synced(from_extra, shift(250)));
        assert_eq!(
            kept_extra.validate(&PlanContext {
                sources: vec![probe, extra],
                ..PlanContext::default()
            }),
            Ok(())
        );
    }

    #[test]
    fn a_sync_asks_for_something_on_a_track_of_its_kind() {
        let probe = matroska();
        let subtitle = TrackRef::input(2);

        // neither a shift nor a stretch moves anything
        let mut nothing = spec(&probe);
        nothing
            .transforms
            .push(synced(subtitle, TrackSync::default()));
        assert_eq!(
            nothing.validate(&plan_context(&probe)),
            Err(vec![SpecError::SyncMovesNothing { track: subtitle }])
        );

        // a shift back past the track's end leaves none of it
        let mut probe_timed = probe.clone();
        let common = probe_timed.tracks[2].common_mut().unwrap();
        common.duration_secs = Some(60.0);
        let mut emptied = spec(&probe_timed);
        let back = |shift_ms| TrackSync {
            shift_ms,
            stretch: None,
        };
        emptied.transforms.push(synced(subtitle, back(-60_000)));
        assert_eq!(
            emptied.validate(&plan_context(&probe_timed)),
            Err(vec![SpecError::SyncEmptiesTrack { track: subtitle }])
        );
        emptied.transforms[0] = synced(subtitle, back(-59_000));
        assert_eq!(emptied.validate(&plan_context(&probe_timed)), Ok(()));

        // with no sync at all there is no section to name
        let mut none = spec(&probe);
        none.transforms.push(TrackTransform {
            track: subtitle,
            intents: Intents::Subtitle(SubtitleIntents::default()),
        });
        assert_eq!(
            none.validate(&plan_context(&probe)),
            Err(vec![SpecError::TransformEmpty { track: subtitle }])
        );

        // a stretch alone is not empty
        let mut stretched = spec(&probe);
        stretched.transforms.push(synced(
            subtitle,
            TrackSync {
                shift_ms: 0,
                stretch: Some("25/23.976".parse().unwrap()),
            },
        ));
        assert_eq!(stretched.validate(&plan_context(&probe)), Ok(()));

        // a subtitle intent on the audio track
        let mut audio = spec(&probe);
        audio
            .transforms
            .push(synced(TrackRef::input(1), shift(250)));
        assert_eq!(
            audio.validate(&plan_context(&probe)),
            Err(vec![SpecError::TransformKind {
                track: TrackRef::input(1),
                kind: TrackKind::Subtitle,
            }])
        );
    }

    #[test]
    fn an_audio_track_is_shifted_but_never_stretched() {
        let probe = matroska();
        let audio = TrackRef::input(1);
        let audio_sync = |sync| TrackTransform {
            track: audio,
            intents: Intents::of(TrackKind::Audio).with_sync(Some(sync)),
        };
        let validated = |sync| {
            let mut s = spec(&probe);
            s.transforms.push(audio_sync(sync));
            s.validate(&plan_context(&probe))
        };

        assert_eq!(validated(shift(-80)), Ok(()));

        // any stretch is refused as one, a ratio that is invalid anyway too
        for ratio in ["25/23.976", "0/1"] {
            let stretched = TrackSync {
                shift_ms: 250,
                stretch: Some(ratio.parse().unwrap()),
            };
            assert_eq!(
                validated(stretched),
                Err(vec![SpecError::SyncStretchesAudio { track: audio }]),
                "{ratio}"
            );
        }

        // the other gates hold as they do for a subtitle
        assert_eq!(
            validated(TrackSync::default()),
            Err(vec![SpecError::SyncMovesNothing { track: audio }])
        );
        // extracted and left out: the extraction keeps the source's timing
        let mut dropped = spec(&probe);
        dropped
            .select_tracks(&[TrackRef::input(0), TrackRef::input(2)])
            .unwrap();
        dropped.extracts.push(Extraction::track(audio, "in.ac3"));
        dropped.transforms.push(audio_sync(shift(-80)));
        assert_eq!(
            dropped.validate(&plan_context(&probe)),
            Err(vec![SpecError::SyncNotCarried { track: audio }])
        );
    }

    #[test]
    fn a_stretch_multiplies_only_by_a_positive_ratio() {
        let probe = matroska();
        let subtitle = TrackRef::input(2);

        for ratio in ["0/1", "1/0", "-25/24", "25/-24"] {
            let stretch: Rational = ratio.parse().unwrap();
            let mut s = spec(&probe);
            s.transforms.push(synced(
                subtitle,
                TrackSync {
                    shift_ms: 0,
                    stretch: Some(stretch),
                },
            ));
            assert_eq!(
                s.validate(&plan_context(&probe)),
                Err(vec![SpecError::SyncStretchInvalid {
                    track: subtitle,
                    stretch,
                }]),
                "ratio: {ratio}"
            );
        }
    }

    #[test]
    fn a_sync_works_on_a_source_no_conversion_could_read() {
        // the mux syncs whatever it reads, so a borrowed SRT is fine where
        // a Dolby Vision conversion would be refused
        let probe = matroska();
        let mut srt = info(vec![subtitle(0)]);
        srt.container.format = Some("srt".to_owned());
        srt.tracks[0].common_mut().unwrap().codec = "subrip".to_owned();

        let mut s = spec(&probe);
        let source = s.add_extra("subs.srt".into(), &srt).unwrap();
        let borrowed = TrackRef::new(source, 0);
        s.transforms.push(synced(borrowed, shift(-1500)));
        assert_eq!(
            s.validate(&PlanContext {
                sources: vec![probe.clone(), srt.clone()],
                ..PlanContext::default()
            }),
            Ok(())
        );

        // the same source still refuses a conversion
        let mut converted = spec(&probe);
        converted.add_extra("subs.srt".into(), &srt).unwrap();
        converted.transforms.push(to_dv81(borrowed));
        assert_eq!(
            converted.validate(&PlanContext {
                sources: vec![probe, srt],
                ..PlanContext::default()
            }),
            Err(vec![SpecError::TransformKind {
                track: borrowed,
                kind: TrackKind::Video,
            },])
        );
    }

    #[test]
    fn an_encoded_extraction_is_read_from_any_container() {
        let mut probe = matroska();
        probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
        let audio = TrackRef::input(1);
        let mut s = RemuxSpec::keeping_all_to(&probe, "in.mp4", Destination::Untouched);
        s.extracts.push(Extraction::track(audio, "out.flac"));
        assert_eq!(
            s.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Track(audio)
            }]),
            "the probe holds nothing remuxkit's MP4 reader read of the track"
        );

        // ffmpeg writes the encoded track
        s.transforms.push(TrackTransform {
            track: audio,
            intents: Intents::Audio(AudioIntents {
                encode: Some(encode(AudioCodec::Flac, None, None)),
                ..AudioIntents::default()
            }),
        });
        assert_eq!(s.validate(&plan_context(&probe)), Ok(()));
    }

    #[test]
    fn an_audio_encode_has_a_bitrate_exactly_when_it_is_lossy() {
        let probe = matroska();
        let audio = TrackRef::input(1);
        let encoded = |codec, bitrate_kbps| {
            let mut s = spec(&probe);
            s.transforms.push(TrackTransform {
                track: audio,
                intents: Intents::Audio(AudioIntents {
                    encode: Some(AudioEncode {
                        codec,
                        bitrate_kbps,
                        downmix: None,
                    }),
                    ..AudioIntents::default()
                }),
            });
            s.validate(&plan_context(&probe))
        };

        assert_eq!(encoded(AudioCodec::Opus, Some(256)), Ok(()));
        assert_eq!(encoded(AudioCodec::Flac, None), Ok(()));
        let lossy = SpecError::EncodeNeedsBitrate {
            track: audio,
            codec: AudioCodec::Opus,
        };
        assert_eq!(encoded(AudioCodec::Opus, None), Err(vec![lossy.clone()]));
        assert_eq!(
            encoded(AudioCodec::Opus, Some(0)),
            Err(vec![lossy.clone()]),
            "0 kbps is no bitrate"
        );
        assert_eq!(
            encoded(AudioCodec::Flac, Some(900)),
            Err(vec![SpecError::EncodeBitrateLossless {
                track: audio,
                codec: AudioCodec::Flac,
            }])
        );
        assert_eq!(
            lossy.to_string(),
            "track 1: Opus is lossy, so it needs a bitrate"
        );
    }

    /// What validate says of `encode` on the audio track of `matroska`,
    /// after `edit` changed the probe
    fn encode_errors(edit: impl Fn(&mut MediaInfo), encode: AudioEncode) -> Vec<SpecError> {
        let mut probe = matroska();
        edit(&mut probe);
        let mut s = spec(&probe);
        s.transforms.push(TrackTransform {
            track: TrackRef::input(1),
            intents: Intents::Audio(AudioIntents {
                encode: Some(encode),
                ..AudioIntents::default()
            }),
        });

        s.validate(&plan_context(&probe)).err().unwrap_or_default()
    }

    /// An edit that gives the audio track of `matroska` its channels and
    /// its layout
    fn laid_out(channels: u32, layout: Option<&str>) -> impl Fn(&mut MediaInfo) {
        move |probe| {
            let Track::Audio(audio) = &mut probe.tracks[1] else {
                unreachable!()
            };
            audio.channels = Some(channels);
            audio.channel_layout = layout.map(str::to_owned);
        }
    }

    fn encode(
        codec: AudioCodec,
        bitrate_kbps: Option<u32>,
        downmix: Option<Downmix>,
    ) -> AudioEncode {
        AudioEncode {
            codec,
            bitrate_kbps,
            downmix,
        }
    }

    /// The spec keeping all of `probe`, with track 1.1 kept as well and
    /// encoded to AC-3 at 192 kbps
    fn with_derived(probe: &MediaInfo) -> (RemuxSpec, TrackRef) {
        let derived = TrackRef::input(1).nth_derived(1);
        let mut s = spec(probe);
        s.keep_derived(derived, from_ref(probe)).unwrap();
        s.transforms.push(TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                encode: Some(encode(AudioCodec::Ac3, Some(192), None)),
                ..AudioIntents::default()
            }),
        });

        (s, derived)
    }

    #[test]
    fn a_derived_track_is_kept_or_extracted_beside_its_source_track() {
        let probe = matroska();
        let context = plan_context(&probe);
        let (mut s, derived) = with_derived(&probe);
        assert_eq!(s.validate(&context), Ok(()));

        // the source track may be dropped: the encode reads the file
        s.tracks.retain(|t| t.track_ref() != derived.base());
        assert_eq!(s.validate(&context), Ok(()));

        // an extraction alone uses the encode too
        s.tracks.retain(|t| t.track_ref() != derived);
        assert_eq!(
            s.validate(&context),
            Err(vec![SpecError::TransformUnused { track: derived }])
        );
        s.extracts.push(Extraction::track(derived, "out.ac3"));
        assert_eq!(s.validate(&context), Ok(()));
    }

    #[test]
    fn a_derived_track_needs_an_encode() {
        let probe = matroska();
        let context = plan_context(&probe);
        let (mut s, derived) = with_derived(&probe);
        let without = SpecError::DerivedWithoutEncode { track: derived };

        s.transforms.clear();
        assert_eq!(s.validate(&context), Err(vec![without.clone()]));
        assert_eq!(
            without.to_string(),
            "track 1.1 has no encode, so it would only repeat track 1"
        );

        // a sync alone does not make a stream of its own
        s.transforms.push(TrackTransform {
            track: derived,
            intents: Intents::Audio(AudioIntents {
                sync: Some(TrackSync {
                    shift_ms: 250,
                    stretch: None,
                }),
                encode: None,
            }),
        });
        assert_eq!(s.validate(&context), Err(vec![without]));
    }

    #[test]
    fn only_an_audio_track_has_derived_tracks() {
        let probe = matroska();
        let derived = TrackRef::input(2).nth_derived(1);
        let mut s = spec(&probe);
        s.keep_derived(derived, from_ref(&probe)).unwrap();

        let refused = SpecError::DerivedKind {
            track: derived,
            kind: TrackKind::Subtitle,
        };
        assert_eq!(
            s.validate(&plan_context(&probe)),
            Err(vec![refused.clone()])
        );
        assert_eq!(
            refused.to_string(),
            "track 2.1 is derived from a subtitle track, and only an audio track has derived tracks"
        );
    }

    #[test]
    fn a_derived_selection_names_no_uid() {
        let probe = matroska();
        let (mut s, derived) = with_derived(&probe);
        s.track_mut(derived).unwrap().uid = Some(7);

        let refused = SpecError::DerivedWithUid { track: derived };
        assert_eq!(
            s.validate(&plan_context(&probe)),
            Err(vec![refused.clone()])
        );
        assert_eq!(
            refused.to_string(),
            "track 1.1 is derived, so it has no UID yet, but its selection names one"
        );
    }

    #[test]
    fn a_derived_track_of_no_track_is_unknown() {
        let probe = matroska();
        let (mut s, derived) = with_derived(&probe);
        let unknown = TrackRef::input(9).nth_derived(1);
        s.track_mut(derived).unwrap().id = 9;
        s.transforms[0].track = unknown;

        assert_eq!(
            s.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::UnknownTrack { track: unknown },
                SpecError::UnknownTrack { track: unknown },
            ]),
            "once for the selection and once for the transform"
        );
    }

    /// ffmpeg decodes no Blu-ray LPCM of 20 bits, and mkvmerge writes noise
    /// of it [measured]. A job that keeps such a track is refused by the
    /// track's name, once beside an encode of it. LPCM of 16 or 24 bits,
    /// which ffprobe gives a sample format, and a job that leaves the track
    /// out, are not
    #[test]
    fn bluray_lpcm_of_20_bits_is_refused_by_name() {
        let film = |bits: u8, sample_format: Option<&str>| {
            let mut probe = info(vec![video(0), audio(1, None)]);
            probe.container.format = Some("mpegts".to_owned());
            probe.tracks[0].common_mut().unwrap().codec = "h264".to_owned();
            let Track::Audio(lpcm) = &mut probe.tracks[1] else {
                unreachable!()
            };
            lpcm.common.codec = "pcm_bluray".to_owned();
            lpcm.bit_depth = Some(bits);
            let printed = |format: &str| {
                let format = FfprobeValue::Scalar(format.into());
                std::sync::Arc::new(vec![("sample_fmt".to_owned(), format)])
            };
            lpcm.common.ffprobe = sample_format.map(printed);
            probe
        };

        let twenty = film(20, None);
        let undecoded = PipedTrackRefusal::BlurayLpcmUndecoded { bits: Some(20) };
        let refused = SpecError::TrackRefused {
            track: TrackRef::input(1),
            refusal: TrackRefusal::Piped(undecoded),
        };
        let mut s = RemuxSpec::keeping_all(&twenty, "in.m2ts", "out.mkv");
        assert_eq!(
            s.validate(&plan_context(&twenty)),
            Err(vec![refused.clone()])
        );
        assert_eq!(
            refused.to_string(),
            "track 1 cannot be remuxed: it is Blu-ray LPCM of 20 bits, which ffmpeg does not decode. Leave it out to run the job"
        );
        s.tracks.retain(|track| track.id != 1);
        assert_eq!(s.validate(&plan_context(&twenty)), Ok(()));

        let (s, _) = with_derived(&twenty);
        assert_eq!(s.validate(&plan_context(&twenty)), Err(vec![refused]));

        for (bits, sample_format) in [(16, "s16"), (24, "s32")] {
            let file = film(bits, Some(sample_format));
            let s = RemuxSpec::keeping_all(&file, "in.m2ts", "out.mkv");
            assert_eq!(s.validate(&plan_context(&file)), Ok(()), "{bits}");
        }
    }

    /// ffmpeg's own read of an MPEG-TS or an MPEG-PS file times its sound
    /// unlike the remux. In a job that writes a new file the mux feeds the
    /// encode the sound as the remux reads it, or the job is refused by
    /// what keeps it from the muxer: here a kept SubRip track, which
    /// ffmpeg's pipe does not carry of such a file. An encode that a job
    /// writing no new file extracts is refused by the kind of its file
    #[test]
    fn an_encode_from_an_mpeg_stream_is_refused_where_the_mux_does_not_feed_it() {
        let audio = TrackRef::input(1);
        let of_format = |format: &'static str, subtitles: bool| {
            move |probe: &mut MediaInfo| {
                probe.container.format = Some(format.to_owned());
                let picture = match format {
                    "mpeg" => "mpeg2video",
                    _ => "hevc",
                };
                let codecs = [picture, "ac3", "subrip"];
                for (track, codec) in probe.tracks.iter_mut().zip(codecs) {
                    track.common_mut().unwrap().codec = codec.to_owned();
                }
                if !subtitles {
                    probe.tracks.truncate(2);
                }
            }
        };
        let from = |format: &'static str, subtitles: bool| {
            encode_errors(
                of_format(format, subtitles),
                encode(AudioCodec::Flac, None, None),
            )
        };

        let subrip_refused = |kind| SpecError::TrackRefused {
            track: TrackRef::input(2),
            refusal: TrackRefusal::Piped(PipedTrackRefusal::CodecNotCarried {
                codec: "subrip".to_owned(),
                kind,
            }),
        };
        assert_eq!(from("mpegts", true), [subrip_refused("a transport stream")]);
        assert_eq!(from("mpeg", true), [subrip_refused("a program stream")]);
        assert_eq!(from("mpegts", false), []);
        assert_eq!(from("mpeg", false), []);
        let from_mp4 = encode_errors(read_as_mp4, encode(AudioCodec::Flac, None, None));
        assert!(from_mp4.is_empty(), "{from_mp4:?}");

        let dir = tempfile::tempdir().unwrap();
        let mut probe = matroska();
        of_format("mpegts", false)(&mut probe);
        let mut s = spec(&probe);
        s.destination = Destination::Untouched;
        s.transforms.push(TrackTransform {
            track: audio,
            intents: Intents::Audio(AudioIntents {
                encode: Some(encode(AudioCodec::Flac, None, None)),
                ..AudioIntents::default()
            }),
        });
        s.extracts = vec![Extraction::track(audio, dir.path().join("a.flac"))];
        let refused = SpecError::EncodeContainer {
            track: audio,
            format: "MPEG-TS",
        };
        let errors = s.validate(&plan_context(&probe)).unwrap_err();
        assert!(errors.contains(&refused), "{errors:?}");
        assert_eq!(
            refused.to_string(),
            "track 1 cannot be encoded: its source is an MPEG-TS file"
        );
    }

    /// The mux feeds a derived track's encode the track it is derived
    /// from. So the encode of a track derived from a transport stream's
    /// sound is refused no more than the sound's own encode
    #[test]
    fn a_derived_encode_from_an_mpeg_stream_is_fed_its_source_track() {
        let mut probe = matroska();
        probe.container.format = Some("mpegts".to_owned());
        for (track, codec) in probe.tracks.iter_mut().zip(["hevc", "ac3"]) {
            track.common_mut().unwrap().codec = codec.to_owned();
        }
        probe.tracks.truncate(2);

        let (s, _) = with_derived(&probe);
        assert_eq!(s.validate(&plan_context(&probe)), Ok(()));
    }

    #[test]
    fn a_layout_the_encoder_would_move_needs_a_downmix() {
        let audio = TrackRef::input(1);
        let refused = |codec, layout: &str| SpecError::EncodeLayout {
            track: audio,
            codec,
            layout: layout.to_owned(),
        };
        let opus = |downmix| encode(AudioCodec::Opus, Some(96), downmix);

        assert_eq!(
            encode_errors(laid_out(3, Some("2.1")), opus(None)),
            [refused(AudioCodec::Opus, "2.1")]
        );
        assert!(encode_errors(laid_out(3, Some("2.1")), opus(Some(Downmix::Stereo))).is_empty());
        assert!(encode_errors(laid_out(6, Some("5.1(side)")), opus(None)).is_empty());

        // PCM in Matroska names no layout, so ffmpeg takes the default one
        assert_eq!(
            encode_errors(laid_out(3, None), opus(None)),
            [refused(AudioCodec::Opus, "2.1")]
        );
        assert!(encode_errors(laid_out(6, None), opus(None)).is_empty());

        // the encoder's own downmix takes 7.1 to 5.1. Six channels it does
        // not list stay as they are, and would be mixed
        let ac3 = encode(AudioCodec::Ac3, Some(640), None);
        assert!(encode_errors(laid_out(8, Some("7.1")), ac3).is_empty());
        assert_eq!(
            encode_errors(laid_out(6, Some("hexagonal")), ac3),
            [refused(AudioCodec::Ac3, "hexagonal")]
        );

        // FLAC takes any layout of up to eight channels
        let flac = encode(AudioCodec::Flac, None, None);
        assert!(encode_errors(laid_out(6, Some("hexagonal")), flac).is_empty());
        assert_eq!(
            encode_errors(laid_out(10, None), flac),
            [refused(AudioCodec::Flac, "10 channels")]
        );
        assert_eq!(
            refused(AudioCodec::Opus, "2.1").to_string(),
            "track 1 is 2.1, which Opus takes only through a downmix"
        );
    }

    #[test]
    fn flac_takes_no_floats_and_no_more_than_24_bits() {
        let sampled = |codec: &'static str, bit_depth: Option<u8>, to: AudioCodec| {
            let edit = move |probe: &mut MediaInfo| {
                let Track::Audio(audio) = &mut probe.tracks[1] else {
                    unreachable!()
                };
                audio.common.codec = codec.to_owned();
                audio.bit_depth = bit_depth;
            };
            let kbps = (!to.is_lossless()).then_some(256);
            encode_errors(edit, encode(to, kbps, None))
        };
        let refused = [SpecError::EncodeSampleFormat {
            track: TrackRef::input(1),
        }];

        assert_eq!(sampled("pcm_f32le", None, AudioCodec::Flac), refused);
        assert_eq!(sampled("pcm_s32le", None, AudioCodec::Flac), refused);
        assert_eq!(sampled("wavpack", Some(32), AudioCodec::Flac), refused);
        assert!(sampled("pcm_s24le", Some(24), AudioCodec::Flac).is_empty());
        assert!(sampled("truehd", Some(24), AudioCodec::Flac).is_empty());
        assert!(sampled("pcm_f32le", None, AudioCodec::Opus).is_empty());
    }

    #[test]
    fn a_lossy_rate_is_one_the_encoder_writes_the_tracks_channels_at() {
        let audio = TrackRef::input(1);
        let surround = || laid_out(8, Some("7.1"));
        let refused = |errors: Vec<SpecError>| match &errors[..] {
            [SpecError::EncodeBitrate { rates, .. }] => rates.to_string(),
            other => panic!("no bitrate error: {other:?}"),
        };

        // AC-3 writes 7.1 as 5.1, from its table
        let ac3 = |kbps| encode(AudioCodec::Ac3, Some(kbps), None);
        assert!(encode_errors(surround(), ac3(640)).is_empty());
        let off_table = encode_errors(surround(), ac3(600));
        assert_eq!(
            off_table[0].to_string(),
            "track 1: AC-3 is not written at 600 kbps, only at 192, 224, 256, 320, 384, 448, 512, 576 or 640 kbps"
        );
        assert_eq!(off_table.len(), 1);
        assert_eq!(
            encode_errors(surround(), ac3(160)),
            [SpecError::EncodeBitrate {
                track: audio,
                codec: AudioCodec::Ac3,
                kbps: 160,
                rates: AudioCodec::Ac3.rates(6, 48_000).unwrap(),
            }],
            "too low for six channels"
        );

        // the channels a downmix leaves
        let opus = |downmix| encode(AudioCodec::Opus, Some(600), downmix);
        assert!(encode_errors(surround(), opus(None)).is_empty());
        let stereo = encode_errors(surround(), opus(Some(Downmix::Stereo)));
        assert_eq!(refused(stereo), "12 to 512 kbps");

        // unknown channels take the rates of the encoder's most
        let unknown = encode_errors(|_| {}, encode(AudioCodec::Aac, Some(900), None));
        assert_eq!(refused(unknown), "100 to 700 kbps");

        // E-AC-3's top follows the sample rate
        let at = |sample_rate: u32| {
            let edit = move |probe: &mut MediaInfo| {
                let Track::Audio(audio) = &mut probe.tracks[1] else {
                    unreachable!()
                };
                audio.channels = Some(2);
                audio.sample_rate = Some(sample_rate);
            };
            encode_errors(edit, encode(AudioCodec::Eac3, Some(6000), None))
        };
        assert!(at(48_000).is_empty());
        assert_eq!(refused(at(44_100)), "64 to 5644 kbps");
    }

    #[test]
    fn a_downmix_needs_more_channels_than_it_leaves() {
        let mixed = |channels, downmix| {
            let flac = encode(AudioCodec::Flac, None, Some(downmix));
            encode_errors(laid_out(channels, None), flac)
        };
        let refused = |channels, downmix| SpecError::DownmixNotFewer {
            track: TrackRef::input(1),
            downmix,
            channels,
        };

        assert!(mixed(8, Downmix::Surround51).is_empty());
        assert!(mixed(6, Downmix::Stereo).is_empty());
        assert_eq!(
            mixed(6, Downmix::Surround51),
            [refused(6, Downmix::Surround51)]
        );
        assert_eq!(mixed(2, Downmix::Stereo), [refused(2, Downmix::Stereo)]);
        let hexagonal = laid_out(6, Some("hexagonal"));
        let to_51 = encode(AudioCodec::Ac3, Some(640), Some(Downmix::Surround51));
        assert!(encode_errors(hexagonal, to_51).is_empty());
        assert_eq!(
            refused(2, Downmix::Stereo).to_string(),
            "track 1: a downmix to 2.0 needs more channels than the track's 2"
        );

        // unknown channels are taken on trust
        let unknown = encode(AudioCodec::Flac, None, Some(Downmix::Stereo));
        assert!(encode_errors(|_| {}, unknown).is_empty());
    }

    /// A Matroska file with the PQ HEVC track of `hdr10`, `frames` long
    fn pq(frames: Option<u64>) -> MediaInfo {
        let mut probe = info(vec![hdr10(0)]);
        probe.container.format = Some("matroska,webm".to_owned());
        probe.tracks[0].common_mut().unwrap().frames = frames;
        probe
    }

    /// `probe` with its track 0 declared HLG rather than PQ
    fn on_hlg(mut probe: MediaInfo) -> MediaInfo {
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.color.transfer = Some("arib-std-b67".to_owned());
        v.hdr = HdrFormat::Sdr;
        probe
    }

    /// `probe` with its track 0 coded as AV1. Its tracks have the numbers
    /// and UIDs of a Matroska file
    fn as_av1(mut probe: MediaInfo) -> MediaInfo {
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        as_av1_track(video);
        give_tracks_numbers_and_uids(&mut probe);
        probe
    }

    /// `path` read as `file`
    fn read(path: &str, file: Result<HdrMetadataFile, HdrMetadataFileError>) -> HdrMetadataFiles {
        HdrMetadataFiles::from([(PathBuf::from(path), file)])
    }

    /// An RPU file of `count` RPUs whose first says `profile`, CM v4.0,
    /// letterboxed
    fn rpu_file(count: u64, profile: u8, mapped: bool) -> HdrMetadataFile {
        HdrMetadataFile::Rpu {
            count,
            first: RpuInfo {
                profile,
                enhancement: None,
                dm_version: 2,
                active_area: Some([0, 0, 280, 280]),
                level6: None,
                mapped,
                el_units: false,
                rpus_in_access_unit: 1,
            },
        }
    }

    /// The spec keeping all of `probe`, with `video` on its track 0
    fn with_video(
        probe: &MediaInfo,
        video: VideoIntents,
        files: &HdrMetadataFiles,
    ) -> Result<(), Vec<SpecError>> {
        let mut spec = RemuxSpec::keeping_all(probe, "in.mkv", "out.mkv");
        spec.transforms.push(TrackTransform {
            track: TrackRef::input(0),
            intents: Intents::Video(video),
        });
        spec.validate(&PlanContext {
            sources: vec![probe.clone()],
            files: files.clone(),
            ..PlanContext::default()
        })
    }

    /// The spec keeping all of `probe`, with `dolby_vision` on its track 0
    fn with_dv(
        probe: &MediaInfo,
        dolby_vision: DolbyVision,
        files: &HdrMetadataFiles,
    ) -> Result<(), Vec<SpecError>> {
        let video = VideoIntents {
            dolby_vision: Some(dolby_vision),
            hdr10plus: None,
            encode: None,
        };
        with_video(probe, video, files)
    }

    #[test]
    fn an_rpu_file_is_read_counted_and_fits_the_picture() {
        let video = TrackRef::input(0);
        let path = "other.rpu.bin";
        let from_file = |target| DolbyVision {
            source: RpuSource::File(path.into()),
            target,
            ..DolbyVision::default()
        };
        let to_81 = || from_file(DvTarget::Profile81);
        let unreadable = |reason: &str| {
            Err(vec![SpecError::HdrMetadataFileUnreadable {
                track: video,
                path: path.into(),
                reason: reason.to_owned(),
            }])
        };
        let probe = pq(Some(10));

        // the file's first RPU says the profile, its count the frames
        let p7 = read(path, Ok(rpu_file(10, 7, true)));
        assert_eq!(with_dv(&probe, to_81(), &p7), Ok(()));
        assert_eq!(
            with_dv(&probe, to_81(), &HdrMetadataFiles::new()),
            unreadable("the file was not read")
        );
        let invalid = HdrMetadataFileError::Invalid("the file holds no RPU".to_owned());
        assert_eq!(
            with_dv(&probe, to_81(), &read(path, Err(invalid))),
            unreadable("the file holds no RPU")
        );
        let json = HdrMetadataFile::Hdr10Plus {
            count: 10,
            scenes_cover_frames: true,
        };
        assert_eq!(
            with_dv(&probe, to_81(), &read(path, Ok(json))),
            unreadable("the file holds HDR10+ metadata, not RPUs")
        );
        let short = read(path, Ok(rpu_file(9, 7, true)));
        assert_eq!(
            with_dv(&probe, to_81(), &short),
            Err(vec![SpecError::RpuFileCount {
                track: video,
                rpus: 9,
                frames: 10,
            }])
        );
        // a track without a frame count is counted by the pass
        assert_eq!(with_dv(&pq(None), to_81(), &short), Ok(()));
        assert_eq!(
            with_dv(&probe, to_81(), &read(path, Ok(rpu_file(10, 5, false)))),
            Err(vec![SpecError::RpuFileProfile {
                track: video,
                profile: 5,
            }])
        );

        // the targets are the file's: a profile 8 file is kept, never made MEL
        let p8 = read(path, Ok(rpu_file(10, 8, false)));
        assert_eq!(with_dv(&probe, from_file(DvTarget::Keep), &p8), Ok(()));
        assert_eq!(
            with_dv(&probe, from_file(DvTarget::Mel), &p8),
            Err(vec![SpecError::DolbyVisionTargetUnavailable {
                track: video,
                target: DvTarget::Mel,
                allowed: vec![DvTarget::Keep],
                codec: Some(VideoCodec::Hevc),
                kept: None,
            }])
        );
        // CM v2.9 asks the file's RPU, which is v4.0 here
        let v29 = DolbyVision {
            cm_version: Some(CmVersion::V29),
            ..from_file(DvTarget::Keep)
        };
        assert_eq!(with_dv(&probe, v29, &p8), Ok(()));

        // the picture: HEVC, and PQ or HLG
        assert_eq!(
            with_dv(&matroska(), to_81(), &p8),
            Err(vec![SpecError::DolbyVisionNeedsHdr {
                track: video,
                found: HdrFormat::Sdr,
            }])
        );
        // the mux writes the file into an AV1 track
        let av1 = as_av1(pq(Some(10)));
        assert_eq!(with_dv(&av1, from_file(DvTarget::Keep), &p8), Ok(()));
        // Dolby Vision of the track's own changes nothing: profile 7 has a PQ
        // picture, while profile 5's picture is IPT, which the file's RPUs
        // misread
        let mut p7_track = dolby_vision(DvProfile::P7);
        let Track::Video(v) = &mut p7_track.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.color.transfer = Some("smpte2084".to_owned());
        assert_eq!(with_dv(&p7_track, to_81(), &p7), Ok(()));
        assert_eq!(
            with_dv(&dolby_vision(DvProfile::P5), to_81(), &p7),
            Err(vec![SpecError::IptPictureNeedsProfile5 {
                track: video,
                picture: DvProfile::P5,
                rpus: 8,
            }])
        );
    }

    #[test]
    fn dolby_vision_is_generated_from_the_tracks_hdr10plus_or_a_json() {
        let video = TrackRef::input(0);
        let generate = |file: Option<&str>| DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::Histogram,
                file: file.map(PathBuf::from),
            },
            ..DolbyVision::default()
        };
        let none = HdrMetadataFiles::new();

        // the frames carry no HDR10+, then no HDR10 static metadata for L6
        assert_eq!(
            with_dv(&pq(Some(10)), generate(None), &none),
            Err(vec![SpecError::NoHdr10PlusToGenerate { track: video }])
        );
        let mut plus = pq(Some(10));
        let Track::Video(v) = &mut plus.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..Default::default()
        });
        assert_eq!(
            with_dv(&plus, generate(None), &none),
            Err(vec![SpecError::GeneratedWithoutLevel6 { track: video }])
        );
        // an L6 edit without a mastering peak is no better
        let l6 = |max_display_mastering_luminance| DolbyVision {
            level6: Some(Level6 {
                max_display_mastering_luminance,
                ..Level6::default()
            }),
            ..generate(None)
        };
        assert_eq!(
            with_dv(&plus, l6(0), &none),
            Err(vec![SpecError::GeneratedLevel6WithoutPeak { track: video }])
        );
        assert_eq!(with_dv(&plus, l6(1000), &none), Ok(()));
        let mut mastered = plus.clone();
        let Track::Video(v) = &mut mastered.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            mastering_primaries: None,
        });
        assert_eq!(with_dv(&mastered, generate(None), &none), Ok(()));
        // the frames' HDR10+ has no blocks to take a peak from
        let blocks = DolbyVision {
            source: RpuSource::Hdr10Plus {
                peak: PeakSource::BrightestBlock,
                file: None,
            },
            ..DolbyVision::default()
        };
        assert_eq!(
            with_dv(&mastered, blocks, &none),
            Err(vec![SpecError::BrightestBlockWithoutMeasurement {
                track: video
            }])
        );

        // a generated RPU is 8.1 and CM v4.0: nothing converts it, v2.9
        // can be asked
        let to_81 = DolbyVision {
            target: DvTarget::Profile81,
            ..generate(None)
        };
        assert_eq!(
            with_dv(&mastered, to_81, &none),
            Err(vec![SpecError::DolbyVisionTargetUnavailable {
                track: video,
                target: DvTarget::Profile81,
                allowed: vec![DvTarget::Keep],
                codec: Some(VideoCodec::Hevc),
                kept: None,
            }])
        );
        let v29 = DolbyVision {
            cm_version: Some(CmVersion::V29),
            ..generate(None)
        };
        assert_eq!(with_dv(&mastered, v29, &none), Ok(()));

        // from a JSON: read, one entry per frame, onto a PQ picture
        let json = "scenes.hdr10plus.json";
        let entries = |count| {
            let file = HdrMetadataFile::Hdr10Plus {
                count,
                scenes_cover_frames: true,
            };
            read(json, Ok(file))
        };
        assert_eq!(
            with_dv(&mastered, generate(Some(json)), &none),
            Err(vec![SpecError::HdrMetadataFileUnreadable {
                track: video,
                path: json.into(),
                reason: "the file was not read".to_owned(),
            }])
        );
        assert_eq!(
            with_dv(&mastered, generate(Some(json)), &entries(12)),
            Err(vec![SpecError::Hdr10PlusFileCount {
                track: video,
                entries: 12,
                frames: 10,
            }])
        );
        assert_eq!(
            with_dv(&mastered, generate(Some(json)), &entries(10)),
            Ok(())
        );
        // generating lays its shots out by the summary
        let unsummed = HdrMetadataFile::Hdr10Plus {
            count: 10,
            scenes_cover_frames: false,
        };
        assert_eq!(
            with_dv(&mastered, generate(Some(json)), &read(json, Ok(unsummed))),
            Err(vec![SpecError::HdrMetadataFileUnreadable {
                track: video,
                path: json.into(),
                reason:
                    "its scene summary does not cover its frames in order, which generating needs"
                        .to_owned(),
            }])
        );
        // the JSON serves a track whose frames carry none
        let mut plain = pq(Some(10));
        let Track::Video(v) = &mut plain.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.hdr10 = Some(Hdr10Info {
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            ..Hdr10Info::default()
        });
        assert_eq!(with_dv(&plain, generate(Some(json)), &entries(10)), Ok(()));
        assert_eq!(
            with_dv(&on_hlg(plain), generate(Some(json)), &entries(10)),
            Err(vec![SpecError::Hdr10PlusNeedsPq {
                track: video,
                found: HdrFormat::Sdr,
            }])
        );
    }

    /// A PQ track whose picture can be measured: 10-bit 4:2:0 with the
    /// BT.2020 matrix and a mastering display
    fn measurable_pq() -> MediaInfo {
        let mut probe = pq(Some(10));
        let video = video_of(&mut probe);
        video.pix_fmt = Some("yuv420p10le".to_owned());
        video.color.matrix = Some("bt2020nc".to_owned());
        video.hdr10 = Some(Hdr10Info {
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            ..Hdr10Info::default()
        });
        probe
    }

    /// Track 0 of `probe`
    fn video_of(probe: &mut MediaInfo) -> &mut VideoTrack {
        let Track::Video(video) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        video
    }

    /// Intents of HDR10+ measured from the picture, and of `dolby_vision`
    fn measured(dolby_vision: Option<DolbyVision>) -> VideoIntents {
        VideoIntents {
            dolby_vision,
            hdr10plus: Some(Hdr10Plus::Measured),
            encode: None,
        }
    }

    /// RPUs generated from HDR10+ measured from the picture
    fn generated_from_measurement() -> DolbyVision {
        DolbyVision {
            source: RpuSource::MeasuredHdr10Plus {
                peak: PeakSource::MaxScl,
            },
            ..DolbyVision::default()
        }
    }

    #[test]
    fn each_measure_blocker_says_what_the_picture_is() {
        let message = |edit: fn(&mut VideoTrack)| {
            let mut probe = measurable_pq();
            edit(video_of(&mut probe));
            let errors = with_video(&probe, measured(None), &HdrMetadataFiles::new()).unwrap_err();
            assert!(
                matches!(errors[..], [SpecError::MeasureBlocked { .. }]),
                "{errors:?}"
            );
            errors[0].to_string()
        };

        assert_eq!(
            message(|v| v.pix_fmt = Some("yuv420p12le".to_owned())),
            "track 0 is 12-bit: HDR10+ is measured only on a 10-bit picture"
        );
        assert_eq!(
            message(|v| v.pix_fmt = Some("yuv420p".to_owned())),
            "track 0 is 8-bit: HDR10+ is measured only on a 10-bit picture"
        );
        assert_eq!(
            message(|v| v.pix_fmt = Some("yuv444p10le".to_owned())),
            "track 0 is 4:4:4: HDR10+ is measured only on a 4:2:0 picture"
        );
        assert_eq!(
            message(|v| v.pix_fmt = None),
            "track 0 is of an unknown pixel format: HDR10+ is measured only on a 4:2:0 picture"
        );
        assert_eq!(
            message(|v| v.color.matrix = Some("bt709".to_owned())),
            "track 0 has the bt709 matrix: HDR10+ is measured only with the BT.2020 non-constant matrix"
        );
        assert_eq!(
            message(|v| v.color.matrix = None),
            "track 0 declares no matrix: HDR10+ is measured only with the BT.2020 non-constant matrix"
        );
        assert_eq!(
            message(|v| v.bitstream = Some(BitstreamInfo {
                interlaced: true,
                ..BitstreamInfo::default()
            })),
            "track 0 is interlaced: HDR10+ is measured only on a progressive picture"
        );
        assert_eq!(
            message(|v| v.turned_by_container = true),
            "track 0 is turned by its container: the picture measured would not be the one shown"
        );
        assert_eq!(
            message(|v| v.hdr = HdrFormat::DolbyVision(DvProfile::P5)),
            "track 0 is Dolby Vision P5: its picture is IPT, not HDR10"
        );
    }

    #[test]
    fn a_measurement_needs_a_pq_picture_it_can_measure() {
        let video = TrackRef::input(0);
        let none = HdrMetadataFiles::new();
        let generated = || Some(generated_from_measurement());

        assert_eq!(with_video(&measurable_pq(), measured(None), &none), Ok(()));
        assert_eq!(
            with_video(&measurable_pq(), measured(generated()), &none),
            Ok(())
        );
        let not_pq = Err(vec![SpecError::Hdr10PlusNeedsPq {
            track: video,
            found: HdrFormat::Sdr,
        }]);
        assert_eq!(
            with_video(&on_hlg(measurable_pq()), measured(None), &none),
            not_pq
        );

        // RPUs generated from the measurement add no second blocker error
        let mut deep = measurable_pq();
        video_of(&mut deep).pix_fmt = Some("yuv420p12le".to_owned());
        let too_deep = Err(vec![SpecError::MeasureBlocked {
            track: video,
            blocker: MeasureBlocker::BitDepth(12),
        }]);
        assert_eq!(with_video(&deep, measured(generated()), &none), too_deep);

        // generated RPUs need L6 values, from the track or an edit
        let mut unmastered = measurable_pq();
        video_of(&mut unmastered).hdr10 = None;
        assert_eq!(
            with_dv(&unmastered, generated_from_measurement(), &none),
            Err(vec![SpecError::GeneratedWithoutLevel6 { track: video }])
        );

        // an encode refuses an interlaced picture itself
        let mut interlaced = measurable_pq();
        video_of(&mut interlaced).bitstream = Some(BitstreamInfo {
            interlaced: true,
            ..BitstreamInfo::default()
        });
        let encoded = VideoIntents {
            encode: Some(x265_encode()),
            ..measured(None)
        };
        let errors = with_video(&interlaced, encoded, &none).unwrap_err();
        assert!(errors.contains(&SpecError::EncodeInterlaced { track: video }));
        let blocked = |e: &SpecError| matches!(e, SpecError::MeasureBlocked { .. });
        assert!(!errors.iter().any(blocked), "{errors:?}");
    }

    #[test]
    fn an_av1_picture_is_measured_and_takes_the_measured_hdr10plus_on_bt2020_alone() {
        let video = TrackRef::input(0);
        let none = HdrMetadataFiles::new();
        let generated = || Some(generated_from_measurement());
        let mut av1 = as_av1(measurable_pq());

        // the picture declares no BT.2020 primaries, which HDR10+ in AV1
        // needs. RPUs generated from the measurement write no HDR10+, and an
        // encode into HEVC writes no AV1
        assert_eq!(
            with_video(&av1, measured(None), &none),
            Err(vec![SpecError::Av1Hdr10PlusColour { track: video }])
        );
        assert_eq!(with_dv(&av1, generated_from_measurement(), &none), Ok(()));
        let into_hevc = VideoIntents {
            encode: Some(x265_encode()),
            ..measured(None)
        };
        assert_eq!(with_video(&av1, into_hevc, &none), Ok(()));
        // a measurement extracted to a JSON alone writes no AV1
        let mut extracted = RemuxSpec::keeping_all_to(&av1, "in.mkv", Destination::Untouched);
        extracted.extracts = vec![Extraction::hdr10plus(video, "out.json")];
        extracted.transforms = vec![TrackTransform {
            track: video,
            intents: Intents::Video(measured(None)),
        }];
        assert_eq!(extracted.validate(&plan_context(&av1)), Ok(()));

        video_of(&mut av1).color.primaries = Some("bt2020".to_owned());
        assert_eq!(with_video(&av1, measured(None), &none), Ok(()));
        assert_eq!(with_video(&av1, measured(generated()), &none), Ok(()));
        // a picture of 12 bits is not measured, in AV1 as in HEVC
        video_of(&mut av1).pix_fmt = Some("yuv420p12le".to_owned());
        assert_eq!(
            with_video(&av1, measured(None), &none),
            Err(vec![SpecError::MeasureBlocked {
                track: video,
                blocker: MeasureBlocker::BitDepth(12),
            }])
        );
    }

    #[test]
    fn hdr10plus_from_a_file_goes_onto_a_pq_picture_one_entry_per_frame() {
        let video = TrackRef::input(0);
        let json = "other.hdr10plus.json";
        let from_file = || VideoIntents {
            dolby_vision: None,
            hdr10plus: Some(Hdr10Plus::File(json.into())),
            encode: None,
        };
        // injecting does not read the scene summary
        let entries = |count| {
            let file = HdrMetadataFile::Hdr10Plus {
                count,
                scenes_cover_frames: false,
            };
            read(json, Ok(file))
        };
        let unreadable = |reason: &str| {
            Err(vec![SpecError::HdrMetadataFileUnreadable {
                track: video,
                path: json.into(),
                reason: reason.to_owned(),
            }])
        };

        assert_eq!(with_video(&pq(Some(10)), from_file(), &entries(10)), Ok(()));
        assert_eq!(
            with_video(&pq(Some(10)), from_file(), &HdrMetadataFiles::new()),
            unreadable("the file was not read")
        );
        let rpus = read(json, Ok(rpu_file(10, 8, false)));
        assert_eq!(
            with_video(&pq(Some(10)), from_file(), &rpus),
            unreadable("the file holds RPUs, not HDR10+ metadata")
        );
        assert_eq!(
            with_video(&pq(Some(10)), from_file(), &entries(3)),
            Err(vec![SpecError::Hdr10PlusFileCount {
                track: video,
                entries: 3,
                frames: 10,
            }])
        );
        assert_eq!(with_video(&pq(None), from_file(), &entries(3)), Ok(()));

        assert_eq!(
            with_video(&on_hlg(pq(Some(10))), from_file(), &entries(10)),
            Err(vec![SpecError::Hdr10PlusNeedsPq {
                track: video,
                found: HdrFormat::Sdr,
            }])
        );
        // HDR10+ goes into AV1 on BT.2020 alone
        let mut av1 = as_av1(pq(Some(10)));
        assert_eq!(
            with_video(&av1, from_file(), &entries(10)),
            Err(vec![SpecError::Av1Hdr10PlusColour { track: video }])
        );
        let Track::Video(v) = &mut av1.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.color.primaries = Some("bt2020".to_owned());
        v.color.matrix = Some("bt2020nc".to_owned());
        assert_eq!(with_video(&av1, from_file(), &entries(10)), Ok(()));
    }

    #[test]
    fn a_metadata_extraction_needs_the_output_to_carry_it() {
        let video = TrackRef::input(0);
        let probe = pq(Some(10));
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts.push(Extraction::rpu(video, "out.rpu.bin"));
        spec.extracts
            .push(Extraction::hdr10plus(video, "out.hdr10plus.json"));
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![
                SpecError::NoneToExtract {
                    subject: ExtractRef::Rpu(video),
                },
                SpecError::NoneToExtract {
                    subject: ExtractRef::Hdr10Plus(video),
                },
            ])
        );

        // the files a transform brings are what the extractions write
        let (rpu, json) = ("other.rpu.bin", "other.hdr10plus.json");
        let mut files = read(rpu, Ok(rpu_file(10, 7, true)));
        let file = HdrMetadataFile::Hdr10Plus {
            count: 10,
            scenes_cover_frames: true,
        };
        files.extend(read(json, Ok(file)));
        spec.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    source: RpuSource::File(rpu.into()),
                    target: DvTarget::Profile81,
                    ..DolbyVision::default()
                }),
                hdr10plus: Some(Hdr10Plus::File(json.into())),
                encode: None,
            }),
        });
        let context = PlanContext {
            sources: vec![probe.clone()],
            files,
            ..PlanContext::default()
        };
        assert_eq!(spec.validate(&context), Ok(()));
        // and they carry the transform on their own
        spec.destination = Destination::Untouched;
        assert_eq!(spec.validate(&context), Ok(()));
        // a file the pass reads is not written over
        spec.extracts[0] = Extraction::rpu(video, rpu);
        assert_eq!(
            spec.validate(&context),
            Err(vec![SpecError::ExtractPathClash { path: rpu.into() }])
        );
        spec.extracts[0] = Extraction::rpu(video, "out.rpu.bin");
        spec.destination = Destination::new_file(json);
        assert_eq!(spec.validate(&context), Err(vec![SpecError::OutputIsInput]));

        // dropped metadata and removed RPUs leave nothing to extract
        let mut plus = pq(Some(10));
        let Track::Video(v) = &mut plus.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.bitstream = Some(BitstreamInfo {
            hdr10plus: true,
            ..Default::default()
        });
        let mut dropping = RemuxSpec::keeping_all(&plus, "in.mkv", "out.mkv");
        dropping
            .extracts
            .push(Extraction::hdr10plus(video, "out.hdr10plus.json"));
        dropping.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: None,
                hdr10plus: Some(Hdr10Plus::Drop),
                encode: None,
            }),
        });
        assert_eq!(
            dropping.validate(&plan_context(&plus)),
            Err(vec![SpecError::NothingToExtract {
                subject: ExtractRef::Hdr10Plus(video),
            }])
        );
        let fel = dolby_vision(DvProfile::P7);
        let mut removing = RemuxSpec::keeping_all(&fel, "in.mkv", "out.mkv");
        removing
            .extracts
            .push(Extraction::rpu(video, "out.rpu.bin"));
        removing.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(DolbyVision {
                    target: DvTarget::Removed,
                    ..DolbyVision::default()
                }),
                hdr10plus: None,
                encode: None,
            }),
        });
        assert_eq!(
            removing.validate(&plan_context(&fel)),
            Err(vec![SpecError::NothingToExtract {
                subject: ExtractRef::Rpu(video),
            }])
        );

        // the container hands the stream over, and the track exists
        let mut ts = pq(Some(10));
        ts.container.format = Some("mpegts".to_owned());
        let mut spec = RemuxSpec::keeping_all(&ts, "in.ts", "out.mkv");
        spec.extracts.push(Extraction::rpu(video, "out.rpu.bin"));
        assert_eq!(
            spec.validate(&plan_context(&ts)),
            Err(vec![SpecError::ExtractNotMatroska {
                subject: ExtractRef::Rpu(video),
            }])
        );
        let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        spec.extracts
            .push(Extraction::rpu(TrackRef::input(9), "out.rpu.bin"));
        assert_eq!(
            spec.validate(&plan_context(&probe)),
            Err(vec![SpecError::UnknownTrack {
                track: TrackRef::input(9),
            }])
        );
    }

    #[test]
    fn the_rpus_and_hdr10plus_of_an_av1_track_are_changed_and_extracted() {
        let video = TrackRef::input(0);
        let probe = av1_dolby_vision();
        let none = HdrMetadataFiles::new();

        // a pass crops or removes its own RPUs, and drops its HDR10+
        let cropped = DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        };
        let removed = DolbyVision {
            target: DvTarget::Removed,
            ..DolbyVision::default()
        };
        for dolby_vision in [cropped.clone(), removed.clone()] {
            assert_eq!(with_dv(&probe, dolby_vision, &none), Ok(()));
        }
        let dropped = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..VideoIntents::default()
        };
        assert_eq!(with_video(&probe, dropped.clone(), &none), Ok(()));
        // 10.1 of a track of 10.1 needs no conversion, as 8.1 of 8.1 does
        let to_10_1 = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        assert_eq!(
            with_dv(&probe, to_10_1, &none),
            Err(vec![SpecError::DolbyVisionAlready81 {
                track: video,
                kept: KeptRpus {
                    profile: DvProfile::P10 { compat_id: 1 },
                    mapped: true,
                },
            }])
        );

        // the mux makes a sync beside the pass
        let mut synced = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        let sync = TrackSync {
            shift_ms: 40,
            stretch: None,
        };
        synced.transforms = vec![
            TrackTransform {
                track: video,
                intents: Intents::Video(dropped.clone()),
            },
            TrackTransform {
                track: TrackRef::input(1),
                intents: Intents::Audio(AudioIntents {
                    sync: Some(sync),
                    encode: None,
                }),
            },
        ];
        assert_eq!(synced.validate(&plan_context(&probe)), Ok(()));
        // remuxkit's muxer leaves the record out of a WebM file, and keeps
        // HDR10+. A copy keeps the RPUs in the frames, so a WebM file takes
        // a removal
        let mut webm = RemuxSpec::keeping_all(&probe, "in.mkv", "out.webm");
        webm.tracks.retain(|t| t.track_ref() == video);
        webm.transforms = vec![TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(cropped.clone()),
                ..VideoIntents::default()
            }),
        }];
        assert_eq!(
            webm.validate(&plan_context(&probe)),
            Err(vec![SpecError::DolbyVisionInWebm { track: video }])
        );
        let in_webm = Err(vec![SpecError::DolbyVisionInWebm { track: video }]);
        webm.transforms[0].intents = Intents::Video(dropped.clone());
        assert_eq!(webm.validate(&plan_context(&probe)), in_webm);
        webm.transforms.clear();
        assert_eq!(webm.validate(&plan_context(&probe)), in_webm);
        // so does a track whose RPUs have no record
        let mut unrecorded = probe.clone();
        let Track::Video(unrecorded_video) = &mut unrecorded.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        unrecorded_video.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
        assert_eq!(webm.validate(&plan_context(&unrecorded)), in_webm);
        webm.transforms = vec![TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                dolby_vision: Some(removed),
                ..dropped.clone()
            }),
        }];
        assert_eq!(webm.validate(&plan_context(&probe)), Ok(()));
        // a pass that writes no stream converts the RPUs it extracts: those
        // of `extract`, and those of a remux that drops the track
        let cropped_and_extracted = |destination: Destination| {
            let new_file = matches!(destination, Destination::NewFile { .. });
            let mut spec = RemuxSpec::keeping_all_to(&probe, "in.mkv", destination);
            if new_file {
                spec.tracks.retain(|t| t.track_ref() != video);
            }
            spec.extracts.push(Extraction::rpu(video, "out.rpu.bin"));
            spec.transforms = vec![TrackTransform {
                track: video,
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(cropped.clone()),
                    ..VideoIntents::default()
                }),
            }];
            spec
        };
        for destination in [Destination::Untouched, Destination::new_file("out.mkv")] {
            let spec = cropped_and_extracted(destination);
            assert_eq!(spec.validate(&plan_context(&probe)), Ok(()));
        }
        // the track's own extraction is IVF, whose header names a frame rate
        // its frames lie on
        let mut own_file = cropped_and_extracted(Destination::Untouched);
        own_file.extracts.push(Extraction::track(video, "out.ivf"));
        assert_eq!(
            own_file.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractedAv1FrameRate { track: video }])
        );
        let mut rated = probe.clone();
        let Track::Video(v) = &mut rated.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.frame_rate = Some(crate::probe::Rational {
            num: 24000,
            den: 1001,
        });
        assert_eq!(own_file.validate(&plan_context(&rated)), Ok(()));
        // so is a kept track's, which the pass writes out of its copy
        let mut kept = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
        kept.extracts.push(Extraction::track(video, "out.ivf"));
        kept.transforms = own_file.transforms.clone();
        assert_eq!(
            kept.validate(&plan_context(&probe)),
            Err(vec![SpecError::ExtractedAv1FrameRate { track: video }])
        );
        assert_eq!(kept.validate(&plan_context(&rated)), Ok(()));
        // an IVF file keeps the frame rate its header names
        let mut ivf = probe.clone();
        ivf.container.format = Some("ivf".to_owned());
        assert_eq!(own_file.validate(&plan_context(&ivf)), Ok(()));
        // the IVF file of the picture alone, of whose first frame the probe
        // read a sequence header
        ivf.tracks.truncate(1);
        if let Track::Video(video) = &mut ivf.tracks[0] {
            video.coded = Some(CodedHeaders::default());
        }
        assert_eq!(with_dv(&ivf, cropped.clone(), &none), Ok(()));
        // an AV1 stream of OBUs has no frame times. No reader takes such a
        // file
        let mut obu = probe.clone();
        obu.container.format = Some("obu".to_owned());
        let format = "AV1 low overhead OBU".to_owned();
        obu.container.format_long_name = Some(format.clone());
        let unread = SpecError::FileRefused {
            path: "in.mkv".into(),
            refusal: FileRefusal::NoReader {
                format: Some(format),
            },
        };
        assert_eq!(
            with_dv(&obu, cropped.clone(), &none),
            Err(vec![
                unread,
                SpecError::ObuStreamWithoutTimes { track: video }
            ])
        );
        // in place the remux is asked for alone, as of an HEVC track
        let mut in_place = cropped_and_extracted(Destination::InPlace);
        in_place.extracts.clear();
        let errors = in_place.validate(&plan_context(&probe)).unwrap_err();
        assert!(
            matches!(&errors[..], [SpecError::InPlaceNeedsRemux { .. }]),
            "{errors:?}"
        );
        // an encode carries an AV1 track's own
        let encoded = VideoIntents {
            dolby_vision: Some(cropped),
            encode: Some(x265_encode()),
            ..VideoIntents::default()
        };
        assert_eq!(with_video(&probe, encoded, &none), Ok(()));

        // both are extracted out of Matroska and out of IVF
        let extracting = |probe: &MediaInfo, input: &str| {
            let mut spec = RemuxSpec::keeping_all_to(probe, input, Destination::Untouched);
            spec.extracts.push(Extraction::rpu(video, "out.rpu.bin"));
            spec.extracts
                .push(Extraction::hdr10plus(video, "out.hdr10plus.json"));
            spec
        };
        let validated = |probe: &MediaInfo, input: &str| {
            extracting(probe, input).validate(&plan_context(probe))
        };
        assert_eq!(validated(&probe, "in.mkv"), Ok(()));
        let mut ivf = probe.clone();
        ivf.container.format = Some("ivf".to_owned());
        assert_eq!(validated(&ivf, "in.ivf"), Ok(()));

        // the extraction holds the metadata the output carries. An encode of
        // an AV1 track carries both
        let mut encoded = extracting(&probe, "in.mkv");
        encoded.destination = Destination::new_file("out.mkv");
        encoded.transforms.push(TrackTransform {
            track: video,
            intents: Intents::Video(VideoIntents {
                encode: Some(x265_encode()),
                ..VideoIntents::default()
            }),
        });
        assert_eq!(encoded.validate(&plan_context(&probe)), Ok(()));

        // HDR10+ at another version than 1 is not read, out of AV1 as out of
        // HEVC
        let mut version_0 = probe.clone();
        let Track::Video(v) = &mut version_0.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        (v.bitstream.as_mut().unwrap()).hdr10plus_version = Some(0);
        assert_eq!(
            validated(&version_0, "in.mkv"),
            Err(vec![SpecError::Hdr10PlusVersion {
                track: video,
                version: 0,
            }])
        );

        // a codec the pass does not read, and an OBU stream, which holds no
        // times. Its refusal names IVF, once for the track
        let mut h264 = probe.clone();
        let common = h264.tracks[0].common_mut().unwrap();
        (common.codec, common.codec_id) = ("h264".to_owned(), None);
        let not_read = |subject| SpecError::ExtractNotHevcOrAv1 {
            subject,
            codec: "h264".to_owned(),
        };
        assert_eq!(
            validated(&h264, "in.mkv"),
            Err(vec![
                not_read(ExtractRef::Rpu(video)),
                not_read(ExtractRef::Hdr10Plus(video)),
            ])
        );
        let mut obu = probe;
        obu.container.format = Some("obu".to_owned());
        assert_eq!(
            validated(&obu, "in.obu"),
            Err(vec![SpecError::ObuStreamWithoutTimes { track: video }])
        );
    }

    #[test]
    fn an_av1_track_without_a_record_is_the_profile_10_its_first_rpu_gives() {
        let video = TrackRef::input(0);
        let none = HdrMetadataFiles::new();
        // ffmpeg's copy of an IVF file writes no record
        let mut probe = av1_dolby_vision();
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        (v.hdr, v.dovi) = (HdrFormat::DolbyVision(DvProfile::Other(10)), None);

        let cropped = DolbyVision {
            active_area: Some(ActiveArea::Crop),
            ..DolbyVision::default()
        };
        assert_eq!(with_dv(&probe, cropped, &none), Ok(()));
        // its RPUs say 8.1 on a PQ picture with BT.2020, so it is 10.1
        // already
        let to_10_1 = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        assert_eq!(
            with_dv(&probe, to_10_1, &none),
            Err(vec![SpecError::DolbyVisionAlready81 {
                track: video,
                kept: KeptRpus {
                    profile: DvProfile::P10 { compat_id: 1 },
                    mapped: true,
                },
            }])
        );
    }

    #[test]
    fn a_track_without_a_record_kept_as_it_is_gains_one_in_matroska_alone() {
        let video = TrackRef::input(0);
        let none = HdrMetadataFiles::new();
        // as the probe names an AV1 and an HEVC track without a record
        let unrecorded = |codec: VideoCodec, number| {
            let mut probe = av1_dolby_vision();
            let Track::Video(v) = &mut probe.tracks[0] else {
                unreachable!("track 0 is the video");
            };
            v.common.codec = codec.probe_name().to_owned();
            v.common.codec_id = Some(codec.codec_id().to_owned());
            (v.hdr, v.dovi) = (HdrFormat::DolbyVision(DvProfile::Other(number)), None);
            // an AV1 track extracted as IVF names its frame rate
            v.frame_rate = Some(Rational {
                num: 24000,
                den: 1001,
            });
            probe
        };
        let av1 = unrecorded(VideoCodec::Av1, 10);
        let hevc = unrecorded(VideoCodec::Hevc, 8);

        // the pass writes the record of the RPUs it keeps. The track's
        // stream alone holds no record
        let changes_nothing = || Err(vec![SpecError::DolbyVisionChangesNothing { track: video }]);
        for (probe, extracted) in [(&av1, "out.ivf"), (&hevc, "out.hevc")] {
            assert_eq!(with_dv(probe, DolbyVision::default(), &none), Ok(()));
            let mut spec = RemuxSpec::keeping_all_to(probe, "in.mkv", Destination::Untouched);
            spec.transforms.push(TrackTransform {
                track: video,
                intents: Intents::Video(VideoIntents {
                    dolby_vision: Some(DolbyVision::default()),
                    ..VideoIntents::default()
                }),
            });
            spec.extracts.push(Extraction::track(video, extracted));
            assert_eq!(spec.validate(&plan_context(probe)), changes_nothing());
        }

        // a track with a record changes nothing
        let recorded = av1_dolby_vision();
        assert_eq!(
            with_dv(&recorded, DolbyVision::default(), &none),
            changes_nothing()
        );

        // an HEVC track whose RPUs say 8.1 is 8.1 already, as an AV1 one is
        // 10.1. Where the record is written, the CLI's 8.1 keeps its RPUs
        let to_8_1 = DolbyVision {
            target: DvTarget::Profile81,
            ..DolbyVision::default()
        };
        assert_eq!(
            with_dv(&hevc, to_8_1, &none),
            Err(vec![SpecError::DolbyVisionAlready81 {
                track: video,
                kept: KeptRpus {
                    profile: DvProfile::P8 { compat_id: 1 },
                    mapped: true,
                },
            }])
        );
    }

    #[test]
    fn a_scalable_av1_track_is_kept_plainly_and_refused_any_metadata_change() {
        let video = TrackRef::input(0);
        let mut probe = av1_dolby_vision();
        let Track::Video(v) = &mut probe.tracks[0] else {
            unreachable!("track 0 is the video");
        };
        v.av1_scalable = true;
        let context = plan_context(&probe);
        let with = |intents: VideoIntents, extracted: Option<Extraction>| {
            let mut spec = RemuxSpec::keeping_all(&probe, "in.mkv", "out.mkv");
            if intents != VideoIntents::default() {
                spec.transforms.push(TrackTransform {
                    track: video,
                    intents: Intents::Video(intents),
                });
            }
            spec.extracts.extend(extracted);
            spec.validate(&context)
        };
        let scalable = Err(vec![SpecError::ScalableAv1 { track: video }]);

        // the pass copies each unit of a track kept plainly
        assert_eq!(with(VideoIntents::default(), None), Ok(()));
        // the pass would read each unit
        let removed = VideoIntents {
            dolby_vision: Some(DolbyVision {
                target: DvTarget::Removed,
                ..DolbyVision::default()
            }),
            ..VideoIntents::default()
        };
        let dropped = VideoIntents {
            hdr10plus: Some(Hdr10Plus::Drop),
            ..VideoIntents::default()
        };
        let encoded = VideoIntents {
            encode: Some(crate::testing::svt_av1_encode()),
            ..VideoIntents::default()
        };
        let extracted = Extraction::rpu(video, "out.rpu.bin");
        assert_eq!(with(removed.clone(), None), scalable);
        assert_eq!(with(dropped, None), scalable);
        assert_eq!(with(encoded, None), scalable);
        assert_eq!(
            with(VideoIntents::default(), Some(extracted.clone())),
            scalable
        );
        assert_eq!(with(removed, Some(extracted)), scalable, "once a track");

        // the offers hold no section for its metadata
        let metadata =
            |offer: &Offer| matches!(offer, Offer::DolbyVision { .. } | Offer::Hdr10Plus { .. });
        assert!(!offers(video, &probe).iter().any(metadata));
    }
}
