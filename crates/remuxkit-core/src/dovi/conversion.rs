use std::path::PathBuf;

use muxkit::{CodecPrivateEdit, MappingEdits};

use super::inject::Injection;
use super::writer::UnitWriter;
use super::{
    Failure, Generate, convert, decoder_model_warning, extract, inject, require_rpus,
    summary_warnings,
};
use crate::probe::ContainerInfo;
use crate::spec::{DolbyVision, Hdr10Plus};

/// How the video stream is stored
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamFormat {
    /// A bare HEVC stream in Annex B
    Raw,
    Matroska,
    /// A bare AV1 stream in IVF
    Ivf,
    /// An MP4 or a QuickTime file, read by remuxkit's MP4 reader. A pass
    /// reads it and writes no file of it
    Mp4,
}

impl StreamFormat {
    /// The extension of a file of the format
    pub(crate) fn extension(self) -> &'static str {
        match self {
            StreamFormat::Raw => "hevc",
            StreamFormat::Matroska => "mkv",
            StreamFormat::Ivf => "ivf",
            StreamFormat::Mp4 => "mp4",
        }
    }

    /// The name ffprobe gives a file of the format
    pub(crate) fn probe_format(self) -> &'static str {
        match self {
            StreamFormat::Raw => "hevc",
            StreamFormat::Matroska => "matroska,webm",
            StreamFormat::Ivf => "ivf",
            StreamFormat::Mp4 => "mov,mp4,m4a,3gp,3g2,mj2",
        }
    }

    /// The format of `container`. `None` for a file that is neither a bare
    /// stream, Matroska nor MP4
    pub(crate) fn of(container: &ContainerInfo) -> Option<StreamFormat> {
        if container.is_hevc_stream() {
            Some(StreamFormat::Raw)
        } else if container.is_matroska() {
            Some(StreamFormat::Matroska)
        } else if container.is_ivf() {
            Some(StreamFormat::Ivf)
        } else if container.is_mp4() {
            Some(StreamFormat::Mp4)
        } else {
            None
        }
    }
}

/// What one pass does to the stream, from the intents
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Conversion {
    pub(crate) input: PathBuf,
    pub(crate) format: StreamFormat,
    /// The Matroska track number or the MP4 track_ID. `None` for a bare
    /// stream
    pub(crate) track: Option<u64>,
    /// The nanoseconds added to the times of an MP4 track's blocks after
    /// its edit list: the job's move of the file's tracks. 0 for a file of
    /// another format
    pub(crate) moved_nanos: i64,
    /// How a message names the track: `video #0`
    pub(crate) name: String,
    /// `None` when the pass writes only the metadata files
    pub(crate) output: Option<PathBuf>,
    /// How the output is stored: a bare HEVC stream, a Matroska copy of an
    /// AV1 track for mkvmerge, or IVF. Unread without an output
    pub(crate) output_format: StreamFormat,
    /// What the pass makes of the block addition mappings of the track's
    /// entry, where a Matroska copy writes it
    pub(crate) mappings: MappingEdits,
    /// The track's frame rate, as `frame_rate_fraction` gives it. IVF from
    /// an AV1 track of a Matroska file names a rate its frames lie on, and
    /// tries this one first
    pub(crate) frame_rate: Option<(u32, u32)>,
    /// The track's picture size, as the probe reads it from the stream. IVF
    /// from an AV1 track of a Matroska file names it in its header, and
    /// verify checks that header against the probe
    pub(crate) picture: Option<(u32, u32)>,
    /// The IVF file that mkvmerge muxed the Matroska input from
    pub(crate) muxed_ivf: Option<MuxedIvf>,
    /// The file of the frames' times that the pass writes beside the bare
    /// stream of an MP4 track, for mkvmerge. Without the file, mkvmerge
    /// counts a bare stream's frames at one rate
    pub(crate) timestamps: Option<PathBuf>,
    /// The track's own extraction, which the pass writes as IVF out of its
    /// Matroska copy. It is the IVF the pass writes of the track extracted
    /// alone
    pub(crate) extraction: Option<PathBuf>,
    pub(crate) dolby_vision: Option<DolbyVision>,
    pub(crate) hdr10plus: Option<Hdr10Plus>,
    /// The RPU file written in place of the track's RPUs. The track's
    /// enhancement layer is dropped too
    pub(crate) rpu_in: Option<PathBuf>,
    /// The HDR10+ JSON written in place of the track's metadata
    pub(crate) hdr10plus_in: Option<PathBuf>,
    pub(crate) rpu_out: Option<PathBuf>,
    pub(crate) hdr10plus_out: Option<PathBuf>,
    /// The RPU file made from the HDR10+ metadata, for the pass that reads
    /// it as `rpu_in`
    pub(crate) generate: Option<Generate>,
    /// Whether the pass only adds metadata the track lacks: RPUs to a track
    /// without them, or HDR10+ to one without it
    pub(crate) injects: bool,
}

/// The IVF file that mkvmerge muxed a pass's Matroska input from. mkvmerge
/// numbers the AV1 frames of IVF at one rate, and leaves out their own
/// times
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MuxedIvf {
    pub(crate) ivf: PathBuf,
    /// The file of the IVF frames' times, which the pass writes for the
    /// remux
    pub(crate) timestamps: PathBuf,
}

impl Conversion {
    /// The pass this conversion asks for, writing into `out`. `injection`
    /// holds the metadata files the pass writes. A pass without an intent
    /// and without metadata files copies each AV1 unit as it is. It writes a
    /// kept IVF file's track for its times, its av1C and its record alone
    pub(super) fn pass<W: UnitWriter>(
        &self,
        out: W,
        injection: Option<inject::Injection>,
    ) -> convert::Pass<W> {
        let extracts = extract::Extracts::new(
            self.rpu_out.clone(),
            self.hdr10plus_out.clone(),
            self.generate.clone(),
        );
        let copies_units = self.dolby_vision.is_none()
            && self.hdr10plus.is_none()
            && extracts.is_none()
            && injection.is_none();

        convert::Pass::new(out, self.dolby_vision.as_ref(), self.hdr10plus.as_ref())
            .extracting(extracts)
            .injecting(injection)
            .copying_units_if(copies_units)
    }

    /// The metadata files the pass writes into the frames, read whole. A
    /// file that does not read fails here, ahead of anything the pass
    /// writes. `None` without either file
    pub(crate) fn read_injection(&self) -> Result<Option<Injection>, Failure> {
        Injection::read(self.rpu_in.as_deref(), self.hdr10plus_in.as_deref())
    }

    /// Whether the pass uses the track's own RPUs, so the track must have
    /// them
    pub(super) fn requires_rpus(&self) -> bool {
        self.dolby_vision.is_some() && self.rpu_in.is_none()
    }

    /// Whether the pass is asked to change the frames. A pass without an
    /// intent only reads them, for the metadata files it writes out of them
    pub(crate) fn changes_frames(&self) -> bool {
        self.dolby_vision.is_some() || self.hdr10plus.is_some()
    }

    /// Whether the pass changes the track's RPUs or its HDR10+ metadata
    pub(crate) fn changes_dynamic_metadata(&self) -> bool {
        let changes_rpus = (self.dolby_vision.as_ref()).is_some_and(|dv| !dv.asks_nothing());

        changes_rpus || self.hdr10plus.is_some()
    }

    /// Whether an AV1 track's av1C loses the config OBUs that hold a Dolby
    /// Vision RPU or HDR10+ metadata. mkvmerge copies the first unit's RPU
    /// and HDR10+ there when it muxes an IVF file. The frames hold what the
    /// pass writes, so that copy would be stale. A change of either kind
    /// takes both out of the av1C. So does a pass over mkvmerge's mux of an
    /// IVF file, changed or not. HDR10+ AV1 keeps HDR10+ out of the av1C
    pub(crate) fn strips_av1c(&self) -> bool {
        self.changes_dynamic_metadata() || self.muxed_ivf.is_some()
    }

    /// The edit of an AV1 track's av1C where a Matroska copy writes the
    /// track's entry. `CALLER` gives the av1C
    pub(crate) fn av1c_edit(&self) -> CodecPrivateEdit {
        match self.strips_av1c() {
            true => CodecPrivateEdit::FromCaller,
            false => CodecPrivateEdit::Keep,
        }
    }

    /// The warnings of the pass, which ended with the counts of `summary`.
    /// Fails where the pass used the track's own RPUs and found none
    pub(crate) fn warnings_of_ended_pass(
        &self,
        summary: &convert::Summary,
    ) -> Result<Vec<String>, Failure> {
        require_rpus(self.requires_rpus(), summary)?;

        Ok(self.warnings(summary))
    }

    /// The warnings of the pass whose counts are `summary`
    pub(super) fn warnings(&self, summary: &convert::Summary) -> Vec<String> {
        let mut warnings = summary_warnings(summary);
        warnings.extend(decoder_model_warning(&self.name, summary));

        warnings
    }
}
