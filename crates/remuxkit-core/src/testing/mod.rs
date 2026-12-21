#[cfg(test)]
pub(crate) mod av1;
mod av1_test_pattern;
mod avi;
mod bluray_lpcm;
mod h264_units;
#[cfg(test)]
mod matroska_edits;
mod matroska_hevc;
mod mp4_boxes;
mod mp4_edit_shapes;
mod mp4_entries;
mod mpeg_ps;
mod mpeg_ts;
mod mpeg_video;
mod ogg_pages;
#[cfg(test)]
pub(crate) mod script_job;
mod vc1;
mod vobsub;
mod vpx;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use fearless_simd::Level;
use hdr10plus::metadata_json::MetadataJsonRoot;
use hevc_parser::hevc::{NAL_CRA_NUT, NAL_SEI_PREFIX, NAL_VPS, NALUnit};

use crate::chapter_file::ChapterFile;
use crate::mp4::CarryEditRefusal;
use crate::plan::PlanContext;
use crate::probe::{
    self, Attachment, AudioTrack, ColorInfo, ContainerInfo, DoviInfo, DvProfile, Enhancement,
    Hdr10Info, HdrFormat, Level6, MediaInfo, Mp4Answer, Mp4Facts, Mp4Refusal, RpuInfo,
    SourceChapter, SourceChapters, SpatialAudio, SubtitleKind, SubtitleTrack, Track, TrackCommon,
    VideoTrack,
};
use crate::spec::{
    EncoderParameters, EncoderSettings, NvencPreset, Parameter, Preset, VideoCodec, VideoEncode,
    VideoEncoder, X265Preset,
};
use crate::tools::{DecodeOn, LinkedTool, ToolProgram, Tools};

pub use crate::dovi::{Nal, NalBuf, Stream, StreamBuf, Unit};
pub use av1_test_pattern::{
    AV1_PATTERN_FRAMES, AV1_PATTERN_RATE, AV1_PATTERN_SIZE, SVT_STATIC_HDR10_PARAMS,
    encode_av1_test_pattern, lossless_hevc_twin,
};
pub use avi::{AviChunk, AviHead, AviStream, avi, avi_with, bitmap_info_header, riff_chunk};
pub use bluray_lpcm::{
    BlurayLpcmLayout, LPCM_3_0, LPCM_5_1, LPCM_7_1, LPCM_MONO, LPCM_STEREO, bluray_lpcm_payload,
};
pub use h264_units::{
    H264_ACCESS_UNIT_DELIMITER, H264_B_SLICE, H264_END_OF_SEQUENCE, H264_END_OF_STREAM,
    H264_FILLER_DATA, H264_I_SLICE, H264_IDR_SLICE, H264_NON_IDR_SLICE, H264_P_SLICE, H264_PPS,
    H264_RECOVERY_POINT, H264_RECOVERY_POINT_PAYLOAD, H264_SEI, H264_SI_SLICE, H264_SPS,
    H264OrderCount, H264Slice, H264Sps, h264_pps, h264_pps_of_redundant_pictures, h264_sei,
    h264_unit,
};
#[cfg(test)]
pub use matroska_edits::{
    float_element, pq_static_values, set_track_entry_fields, with_blocks_from,
    with_frames_on_their_rate, with_frames_xiph_laced,
};
pub use matroska_hevc::{
    hevc_frame, hvcc, matroska_hevc, matroska_hevc_timed, matroska_hevc_with_timestamp_scale,
};
pub use mp4_boxes::{
    IDENTITY_MATRIX, Mp4Edit, Mp4File, Mp4RandomAccess, Mp4Run, Mp4Sample, Mp4Track,
    UNDETERMINED_LANGUAGE, ftyp, lpcm_entry, mp4_box, mp4_full_box, mp4_large_box, mp4_mvex,
    pcm_sound_entry, sample_entry, sound_entry, visual_entry, with_first_track_shown_a_frame_early,
    with_fragments, with_track_edits, with_track_width, without_track_edits,
};
pub use mp4_edit_shapes::{Mp4EditShapes, beside_primed_aac};
pub use mp4_entries::{
    alac_box, colr, dfla, dolby_vision_box, dops, enda, esds, pasp, pcmc, timed_text_entry,
    timed_text_sample, wave,
};
pub use mpeg_ps::{DVD_AC3, DVD_DTS, PS_PRIVATE_STREAM_1, PsStream, mpeg_ps};
pub use mpeg_ts::{
    TS_AC3, TS_HEVC, TS_PGS, TS_PRIVATE_STREAM_1, TS_TICKS_PER_SECOND, TS_VIDEO_STREAM, TsStream,
    TsUnit, hdmv_mpeg_ts, mpeg_ts,
};
pub use mpeg_ts::{TS_ADTS_AAC, TS_AUDIO_STREAM};
pub use mpeg_ts::{TS_LPCM, TS_VC1};
pub use mpeg_video::{
    MPEG_23_976, MPEG_25, MPEG_29_97, MPEG_50, MPEG_59_94, MPEG_B_PICTURE, MPEG_BOTTOM_FIELD,
    MPEG_FRAME, MPEG_I_PICTURE, MPEG_P_PICTURE, MPEG_SEQUENCE_END, MPEG_TOP_FIELD, Mpeg2Picture,
    mpeg_group_of_pictures, mpeg1_picture, mpeg1_sequence_header, mpeg2_picture,
    mpeg2_sequence_header,
};
pub use muxkit::testing::{
    Element, block, block_group, cluster, matroska, seek_head, simple_block, track_entry, zlib,
};
pub use ogg_pages::{BEGINS_A_STREAM, ENDS_A_STREAM, ogg_page, ogg_page_laced, ogg_pages_of};
pub use vc1::{Vc1Picture, vc1_entry_point, vc1_frame, vc1_sequence_header};
pub use vobsub::{VobSubCue, sub_picture_unit, vobsub_pair};
pub use vpx::{
    VP9_8_BIT_420, Vp9Format, vp8_inter_frame, vp8_key_frame, vp9_existing_frame_shown,
    vp9_inter_frame, vp9_key_frame, vp9_superframe, vpx_ivf,
};

/// The bundle's helper as ffmpeg
pub fn ffmpeg() -> ToolProgram {
    bundle_helper(LinkedTool::Ffmpeg)
}

/// The bundle's helper as ffprobe
pub fn ffprobe() -> ToolProgram {
    bundle_helper(LinkedTool::Ffprobe)
}

fn bundle_helper(tool: LinkedTool) -> ToolProgram {
    ToolProgram::Linked {
        exe: remuxkit_ffmpeg::TEST_HELPER.into(),
        tool,
    }
}

/// A tool in the repo's `tools/`, when it is there
pub fn dev_tool(name: &str) -> Option<PathBuf> {
    assert!(
        !matches!(name, "ffmpeg" | "ffprobe"),
        "the tests run the linked {name} through `testing::{name}()`"
    );
    let tool = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));

    tool.is_file().then_some(tool)
}

/// Every SIMD level the CPU runs. The best comes first. On x86 the last
/// is SSE2, the baseline
pub fn simd_levels() -> Vec<Level> {
    let best = Level::new();
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let levels = [
        best.as_avx512().map(Level::Avx512),
        best.as_avx2().map(Level::Avx2),
        best.as_sse4_2().map(Level::Sse4_2),
        best.as_sse2().map(Level::Sse2),
    ]
    .into_iter()
    .flatten()
    .collect();
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    let levels = vec![best];

    levels
}

/// The variable that names the encoders this machine has, for the GPU
/// tests: `nvenc,vulkan,amf`
const GPU_ENCODERS: &str = "REMUXKIT_GPU_ENCODERS";

/// The variable that names the encoders whose AV1 this machine has, for
/// the GPU tests: `qsv`. Unset, or empty, it names none
const GPU_AV1_ENCODERS: &str = "REMUXKIT_GPU_AV1_ENCODERS";

/// The variable that names the hardware APIs that decode AV1 on this
/// machine, for the GPU tests, by ffmpeg's names: `vulkan,d3d11va`. Unset,
/// or empty, it names none
#[cfg(test)]
const GPU_AV1_DECODERS: &str = "REMUXKIT_GPU_AV1_DECODERS";

/// The encoders `REMUXKIT_GPU_ENCODERS` names. A GPU test fails when the
/// variable is not set, or names an encoder remuxkit does not know
pub fn gpu_encoders() -> Vec<VideoEncoder> {
    let names = std::env::var(GPU_ENCODERS).unwrap_or_else(|_| {
        panic!("{GPU_ENCODERS} names this machine's encoders: nvenc,vulkan,amf")
    });

    encoders_named(&names)
}

/// The encoders `REMUXKIT_GPU_AV1_ENCODERS` names, whose AV1 this machine
/// has. A GPU test fails when the variable names an encoder remuxkit does
/// not know
pub fn gpu_av1_encoders() -> Vec<VideoEncoder> {
    let names = std::env::var(GPU_AV1_ENCODERS).unwrap_or_default();
    if names.trim().is_empty() {
        return Vec::new();
    }

    encoders_named(&names)
}

/// The hardware APIs `REMUXKIT_GPU_AV1_DECODERS` names, which decode AV1
/// on this machine. A GPU test fails when the variable names an API by a
/// name ffmpeg does not give it
#[cfg(test)]
pub(crate) fn gpu_av1_decoders() -> Vec<crate::backends::ffmpeg::HardwareApi> {
    use crate::backends::ffmpeg::HardwareApi;

    let names = std::env::var(GPU_AV1_DECODERS).unwrap_or_default();
    let api_named = |name: &str| {
        (HardwareApi::ALL.into_iter())
            .find(|api| api.ffmpeg_name() == name)
            .unwrap_or_else(|| panic!("ffmpeg names no hardware API {name}"))
    };

    (names.split(',').map(str::trim))
        .filter(|name| !name.is_empty())
        .map(api_named)
        .collect()
}

/// The encoders of `names`, a list such as `nvenc,vulkan`. Panics at a
/// name remuxkit does not know, an empty one too
fn encoders_named(names: &str) -> Vec<VideoEncoder> {
    (names.split(',').map(str::trim))
        .map(|name| {
            serde_json::from_value(name.into())
                .unwrap_or_else(|_| panic!("no encoder is named {name}"))
        })
        .collect()
}

/// The lock each GPU test holds while it runs. GeForce cards run few
/// encodes at once. The GPU tests run one at a time
pub fn gpu_lock() -> MutexGuard<'static, ()> {
    static GPU: Mutex<()> = Mutex::new(());

    GPU.lock().unwrap_or_else(PoisonError::into_inner)
}

/// ffmpeg and ffprobe from the bundle's helper
pub fn dev_tools() -> Tools {
    Tools {
        ffprobe: ffprobe(),
        ffmpeg: ffmpeg(),
        decode_on: DecodeOn::Default,
        encode_gpus: BTreeMap::new(),
    }
}

/// Writes `letterboxed.mkv` into `dir` and returns its path. A picture of
/// 320 by 180 sits between a black bar of 30 rows above it and one below
/// it. It lasts 4 seconds
pub fn letterboxed_file(ffmpeg: &ToolProgram, dir: &Path) -> PathBuf {
    let file = dir.join("letterboxed.mkv");
    let picture = "testsrc2=size=320x180:rate=25:duration=4,pad=320:240:0:30";
    let source = ["-v", "error", "-y", "-f", "lavfi", "-i", picture];
    let encoder = ["-c:v", "mpeg4", "-q:v", "2"];
    let file_text = file.to_string_lossy();
    run_tool(ffmpeg, &[&source[..], &encoder, &[&file_text]].concat());

    file
}

/// Writes 48 frames of a moving picture as 10-bit HEVC with B-frames, at
/// 24000/1001 frames a second. `picture_filters` run after the picture's
/// format. `output_options` come after the encoder's options, ahead of
/// the file
pub fn hevc_source(
    ffmpeg: &ToolProgram,
    picture_filters: &[&str],
    output_options: &[&str],
    to: &Path,
) {
    let picture = "testsrc2=size=128x72:rate=24000/1001,format=yuv420p10le";
    let picture = [&[picture][..], picture_filters].concat().join(",");
    let to = to.to_string_lossy();
    let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", &picture];
    args.extend(["-frames:v", "48", "-c:v", "libx265", "-preset", "ultrafast"]);
    args.extend(output_options);
    args.push(&to);
    run_tool(ffmpeg, &args);
}

/// The colour of `pq_source`'s picture: BT.2020's primaries and matrix,
/// and PQ
pub const PQ_COLOUR: &str =
    "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";

/// Writes `hevc_source`'s frames with `PQ_COLOUR`, top-left chroma and
/// HDR10's static values in their SEI, to `to`. The values are a display
/// with P3's primaries and D65's white, from 0.005 to 1000 cd/m², a MaxCLL
/// of 1000 and a MaxFALL of 400. `picture_filters` run ahead of the colour
pub fn pq_source(ffmpeg: &ToolProgram, picture_filters: &[&str], to: &Path) {
    let display = "master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)";
    let x265_params = format!("{display}L(10000000,50):max-cll=1000,400:chromaloc=2");
    let filters = [picture_filters, &[PQ_COLOUR]].concat();
    hevc_source(ffmpeg, &filters, &["-x265-params", &x265_params], to);
}

/// A 10-bit HEVC track of 48 frames in Matroska, written to `to`. Its
/// picture is larger than the smallest a hardware decoder takes
#[cfg(test)]
pub(crate) fn hardware_hevc_source(ffmpeg: &ToolProgram, to: &Path) {
    hevc_source(ffmpeg, &["scale=384:216"], &["-f", "matroska"], to);
}

/// This machine's Vulkan decoder, when it decodes on a GPU that measures,
/// with that GPU. The GPU's device is shared. `None` on a machine without
/// such a decoder. Panics when the GPU cannot share its device
#[cfg(test)]
pub(crate) fn shared_vulkan_decoder() -> Option<(
    crate::backends::ffmpeg::HardwareDecoder,
    crate::hdr10plus_measure::MeasuringGpu,
)> {
    use std::sync::atomic::AtomicBool;

    use crate::backends::ffmpeg::hardware_decoder;
    use crate::hdr10plus_measure::measuring_gpu;

    let not_cancelled = AtomicBool::new(false);
    let hevc = [VideoCodec::Hevc];
    let hardware =
        hardware_decoder(&ffmpeg(), &DecodeOn::Default, &hevc, &not_cancelled).unwrap()?;
    hardware.gpu()?;
    let mut gpu = measuring_gpu(Some(&hardware), &DecodeOn::Default)?;
    if let Err(failure) = gpu.share_with_decoder(VideoCodec::Hevc) {
        panic!("{} shares no device: {failure}", gpu.name);
    }

    Some((hardware, gpu))
}

/// Runs the encode of `input` into `outputs`, with errors alone in the
/// log. Returns the log when ffmpeg fails
#[cfg(test)]
pub(crate) fn run_encode(
    ffmpeg: &ToolProgram,
    input: &Path,
    outputs: &[crate::backends::ffmpeg::EncodeOutput],
) -> Result<(), String> {
    use crate::backends::ffmpeg::{EncodeInput, encode_args};

    let run = ffmpeg
        .blocking_command()
        .args(["-v", "error", "-y"])
        .args(encode_args(&EncodeInput::File(input), outputs))
        .output()
        .unwrap();

    match run.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&run.stderr).into_owned()),
    }
}

/// The probe of `file` by the tools of `dev_tools`
#[cfg(test)]
pub(crate) fn probed(file: &Path) -> MediaInfo {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime
        .block_on(probe::probe_with(&dev_tools(), file))
        .unwrap()
}

/// Writes `output`, the Matroska file of the one track of `source`, by
/// remuxkit's muxer. `source` is a file of one track that a reader of
/// remuxkit's own reads, such as a bare HEVC stream or an IVF file. The
/// track is number 1
#[cfg(test)]
pub(crate) fn muxed_alone(source: crate::mux::Source, output: &Path) {
    muxed_by_remuxkit(vec![source], &[(0, 0, 0)], output);
}

/// Writes `output` with remuxkit's muxer. Each of `tracks` is a track of a
/// Matroska file, given by the file and its TrackNumber there. The output
/// keeps them in their order, each moved by its milliseconds
#[cfg(test)]
pub(crate) fn muxed_matroska_tracks(output: &Path, tracks: &[(&Path, u64, i64)]) {
    use crate::mux::Source;

    let mut files: Vec<&Path> = Vec::new();
    let mut kept = Vec::new();
    for &(file, number, shift_ms) in tracks {
        let source = match files.iter().position(|known| *known == file) {
            Some(source) => source,
            None => {
                files.push(file);
                files.len() - 1
            }
        };
        kept.push((source, number, shift_ms));
    }

    let sources = files
        .iter()
        .map(|file| Source::Matroska(file.to_path_buf()));

    muxed_by_remuxkit(sources.collect(), &kept, output);
}

/// Writes `output` of `sources` with remuxkit's muxer. Each of `tracks` is
/// the place of its source, its number there and its move in milliseconds.
/// Panics unless the mux succeeds without a warning
#[cfg(test)]
fn muxed_by_remuxkit(
    sources: Vec<crate::mux::Source>,
    tracks: &[(usize, u64, i64)],
    output: &Path,
) {
    use std::sync::atomic::AtomicBool;

    use crate::mux::{Mux, MuxedChapters, MuxedTrack, mux};
    use crate::spec::{Edit, TrackSync};

    let kept = |(place, &(source, number, shift_ms)): (usize, &(usize, u64, i64))| MuxedTrack {
        source,
        number,
        label: place.to_string(),
        uid: 1 + place as u64,
        named: None,
        entry: muxkit::EntryEdits::default(),
        sync: (shift_ms != 0).then_some(TrackSync {
            shift_ms,
            stretch: None,
        }),
        alone: false,
        tap: None,
        conversion: None,
    };
    let job = Mux {
        sources,
        output: output.to_owned(),
        webm: false,
        tracks: tracks.iter().enumerate().map(kept).collect(),
        title: Edit::Keep,
        chapters: MuxedChapters::Keep,
        attached: Vec::new(),
        kept_attachments: Vec::new(),
        most_held_bytes: 1 << 30,
    };
    let warnings = mux(&job, &ffmpeg(), &mut |_| {}, &AtomicBool::new(false)).unwrap();
    assert_eq!(warnings, Vec::<String>::new());
}

/// Writes `output`, the plain remux of every track of `input` into
/// Matroska, by a job of remuxkit's on the tools of `dev_tools`. The job
/// runs on a thread and a runtime of its own, so a test on tokio's runtime
/// can call it too. Panics unless the job succeeds without a warning
#[cfg(test)]
pub(crate) fn plain_remux_by_a_job(input: &Path, output: &Path) {
    use crate::job::JobOutcome;
    use crate::spec::RemuxSpec;

    let remux = async || {
        let tools = dev_tools();
        let probe = probe::probe_with(&tools, input).await.unwrap();
        let spec = RemuxSpec::keeping_all(&probe, input, output);
        let mut running = crate::job::run(&tools, &spec);
        while running.events.recv().await.is_some() {}
        let report = running.wait().await.unwrap();
        assert!(
            matches!(report.outcome, JobOutcome::Success),
            "{input:?}: {:?}",
            report.outcome
        );
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(remux());
        });
    });
}

/// Asserts that ffmpeg decodes `file` without an error line
pub fn assert_decodes(ffmpeg: &ToolProgram, file: &Path) {
    let file = file.to_str().expect("a temporary path is UTF-8");
    let (_, errors) = run_tool(ffmpeg, &["-v", "error", "-i", file, "-f", "null", "-"]);
    assert_eq!(errors, "", "{file} decodes without an error");
}

/// Runs `tool` with `args` and asserts that it succeeds. Returns what it
/// wrote to stdout and to stderr
pub fn run_tool(tool: &ToolProgram, args: &[&str]) -> (String, String) {
    checked_output(tool.blocking_command(), args)
}

/// Runs the linked ffmpeg with `args`, then the path of `name` in `dir`,
/// and asserts that it succeeds. Returns that path
pub fn ffmpeg_to_file(dir: &Path, name: &str, args: &[&str]) -> PathBuf {
    let out = dir.join(name);
    let out_text = out.to_string_lossy().into_owned();
    run_tool(
        &ffmpeg(),
        &[&["-v", "error", "-y"][..], args, &[&out_text]].concat(),
    );

    out
}

/// ffmpeg's inputs of a tone of `seconds` at `rate`, in `layout`
pub fn tone_inputs(seconds: u32, rate: u32, layout: &str) -> Vec<String> {
    let source = format!("sine=frequency=440:sample_rate={rate}:duration={seconds}");
    let to_layout = format!("aformat=channel_layouts={layout}");

    ["-f", "lavfi", "-i", &source, "-af", &to_layout]
        .map(str::to_owned)
        .to_vec()
}

/// What `cmd` with `args` wrote to stdout and to stderr. Asserts that it
/// succeeds
fn checked_output(mut cmd: std::process::Command, args: &[&str]) -> (String, String) {
    let output = cmd.args(args).output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{args:?}: {stdout}{stderr}");

    (stdout, stderr)
}

/// Writes a lossless HEVC encode of `frames` to `to`. `muxer` is ffmpeg's
/// name of the container, `matroska` or `hevc`. Each frame is yuv420p10le
/// of `width` by `height`. The stream is tagged with BT.2020 colour and PQ
pub fn lossless_hevc(
    ffmpeg: &ToolProgram,
    frames: &[Vec<u8>],
    size: (usize, usize),
    muxer: &str,
    to: &Path,
) {
    lossless_hevc_with_options(ffmpeg, frames, size, muxer, "", to);
}

/// `lossless_hevc` with `x265_options` added to x265's options. They take
/// x265's `-x265-params` form, `name=value` joined by `:`
pub fn lossless_hevc_with_options(
    ffmpeg: &ToolProgram,
    frames: &[Vec<u8>],
    (width, height): (usize, usize),
    muxer: &str,
    x265_options: &str,
    to: &Path,
) {
    let raw = to.with_extension("yuv");
    std::fs::write(&raw, frames.concat()).unwrap();
    let size = format!("{width}x{height}");
    let (raw, to) = (raw.to_string_lossy(), to.to_string_lossy());
    let mut args = vec![
        "-v",
        "error",
        "-y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "yuv420p10le",
    ];
    args.extend(["-s", &size, "-r", "24", "-i", &raw, "-c:v", "libx265"]);
    // the colour goes into the stream's VUI alone. ffmpeg's own colour
    // options would convert the picture to it
    let mut x265 =
        "lossless=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:log-level=error"
            .to_owned();
    if !x265_options.is_empty() {
        x265 = format!("{x265}:{x265_options}");
    }
    args.extend([
        "-x265-params",
        &x265,
        "-pix_fmt",
        "yuv420p10le",
        "-f",
        muxer,
        &to,
    ]);
    run_tool(ffmpeg, &args);
}

/// x265's options of an encode in open GOPs of 24 frames. The RASL
/// pictures of each CRA picture reference the GOP before it
const OPEN_GOPS: &str =
    "keyint=24:min-keyint=24:open-gop=1:bframes=4:repeat-headers=1:log-level=error";

/// Writes a bare HEVC stream of open GOPs to `to`, cut at its first CRA
/// picture. That picture's RASL pictures reference the GOP before it, so
/// no decoder can show them
pub fn open_gop_cut_at_cra(ffmpeg: &ToolProgram, to: &Path) {
    let whole = to.with_extension("whole.hevc");
    hevc_source(
        ffmpeg,
        &[],
        &["-x265-params", OPEN_GOPS, "-f", "hevc"],
        &whole,
    );
    let stream = std::fs::read(&whole).unwrap();

    // where each unit's NAL header starts, and its type
    let units: Vec<(usize, u8)> = (2..stream.len())
        .filter(|&at| stream[at - 2..=at] == [0, 0, 1] && at + 3 < stream.len())
        .map(|at| (at + 1, stream[at + 1] >> 1))
        .collect();
    let starts_picture =
        |&(at, kind): &(usize, u8)| NALUnit::is_type_slice(kind) && stream[at + 2] & 0x80 != 0;
    let first_picture = units.iter().find(|unit| starts_picture(unit)).unwrap().0;
    let cra = (units.iter())
        .find(|unit| unit.1 == NAL_CRA_NUT && unit.0 > first_picture && starts_picture(unit))
        .unwrap();
    // the parameter sets, the delimiter and the SEI x265 writes in front of
    // it belong to its access unit
    let before = units.iter().take_while(|unit| unit.0 < cra.0).count();
    let first_of_unit = units[..before]
        .iter()
        .rev()
        .take_while(|(_, kind)| (NAL_VPS..=NAL_SEI_PREFIX).contains(kind))
        .last()
        .unwrap_or(cra);
    // the start code before the header
    let start = first_of_unit.0 - 3;

    std::fs::write(to, &stream[start..]).unwrap();
}

/// Writes the encode of `open_gop_cut_at_cra` to the Matroska file `to`,
/// cut at its first CRA picture. ffmpeg writes the whole encode into
/// Matroska, which times its frames. The cut keeps the blocks from the
/// CRA's on, in file order. Its RASL pictures keep their times, ahead of
/// the CRA's
#[cfg(test)]
pub fn open_gop_cut_at_cra_in_matroska(ffmpeg: &ToolProgram, to: &Path) {
    let whole = to.with_extension("whole.mkv");
    hevc_source(
        ffmpeg,
        &[],
        &["-x265-params", OPEN_GOPS, "-f", "matroska"],
        &whole,
    );
    let file = std::fs::File::open(&whole).unwrap();
    let mut demuxer = matroska_demuxer::MatroskaFile::open(std::io::BufReader::new(file)).unwrap();
    let mut frame = matroska_demuxer::Frame::default();
    let mut slices = Vec::new();
    while demuxer.next_frame(&mut frame).unwrap() {
        slices.push(first_slice_type(&frame.data));
    }

    let cra = (slices.iter().skip(1))
        .position(|kind| *kind == Some(NAL_CRA_NUT))
        .expect("a CRA picture after the first picture");

    with_blocks_from(&whole, to, cra + 1);
}

/// The type of the first slice of `frame`, its NAL units each behind a
/// length of four bytes. `None` without a slice
#[cfg(test)]
fn first_slice_type(frame: &[u8]) -> Option<u8> {
    let mut at = 0;
    while at + 4 < frame.len() {
        let length = u32::from_be_bytes(frame[at..at + 4].try_into().unwrap()) as usize;
        let kind = frame[at + 4] >> 1 & 0x3F;
        if NALUnit::is_type_slice(kind) {
            return Some(kind);
        }

        at += 4 + length;
    }

    None
}

pub fn common(index: u32) -> TrackCommon {
    TrackCommon {
        index,
        codec: "test".to_owned(),
        codec_id: None,
        language: None,
        language_ietf: None,
        title: None,
        default: false,
        forced: false,
        hearing_impaired: false,
        visual_impaired: false,
        commentary: false,
        original: false,
        text_descriptions: false,
        start_secs: None,
        duration_secs: None,
        bit_rate: None,
        size_bytes: None,
        frames: None,
        uid: None,
        number: None,
        unnumbered: None,
        content_encoding_algorithms: None,
        content_encodings: Vec::new(),
        block_additions: false,
        ffprobe: None,
        mp4: None,
        fragmented: None,
    }
}

pub fn video(index: u32) -> Track {
    Track::Video(Box::new(VideoTrack {
        common: common(index),
        width: 1920,
        height: 1080,
        cropping: None,
        sample_aspect: None,
        turned_by_container: false,
        pose: None,
        display_size: None,
        pix_fmt: None,
        bit_depth: None,
        profile: None,
        level: None,
        frame_rate: None,
        average_frame_rate: None,
        color: ColorInfo::default(),
        chroma_location: None,
        hdr: HdrFormat::Sdr,
        hdr10: None,
        dovi: None,
        bitstream: None,
        rpu: None,
        coded: None,
        header: None,
        av1_in_band: None,
        av1_scalable: false,
    }))
}

/// A profile 7 HEVC video track with its RPU, the conversion's subject
pub fn dolby_vision_7(index: u32) -> Track {
    let mut track = video(index);
    if let Track::Video(v) = &mut track {
        v.common.codec_id = Some("V_MPEGH/ISO/HEVC".to_owned());
        v.hdr = HdrFormat::DolbyVision(DvProfile::P7);
        v.dovi = Some(DoviInfo {
            profile: 7,
            level: 6,
            rpu_present: true,
            el_present: true,
            bl_present: true,
            compat_id: 0,
        });
        v.rpu = Some(RpuInfo {
            profile: 7,
            enhancement: Some(Enhancement::Fel),
            dm_version: 2,
            active_area: Some([0, 0, 280, 280]),
            level6: Some(Level6 {
                max_display_mastering_luminance: 4000,
                min_display_mastering_luminance: 50,
                max_content_light_level: 5183,
                max_frame_average_light_level: 1180,
            }),
            mapped: true,
            el_units: false,
            rpus_in_access_unit: 1,
        });
    }
    track
}

/// `dolby_vision_7` with NAL units of the enhancement layer beside its
/// first RPU. The base layer's HDR10 metadata says 1000 nits. The FEL's
/// L6 says a 4000-nit master, so an encode bakes it by default
pub fn brighter_fel(index: u32) -> Track {
    let mut track = dolby_vision_7(index);
    if let Track::Video(v) = &mut track {
        v.rpu.as_mut().expect("the track has an RPU").el_units = true;
        v.hdr10 = Some(Hdr10Info {
            max_cll: Some(1000),
            max_fall: Some(400),
            min_luminance: Some(0.005),
            max_luminance: Some(1000.0),
            mastering_primaries: None,
        });
    }
    track
}

/// An HEVC video track with a PQ transfer and no Dolby Vision: the
/// picture HDR10 and HDR10+ are carried on
pub fn hdr10(index: u32) -> Track {
    let mut track = video(index);
    if let Track::Video(v) = &mut track {
        v.common.codec = "hevc".to_owned();
        v.common.codec_id = Some("V_MPEGH/ISO/HEVC".to_owned());
        v.hdr = HdrFormat::Hdr10;
        v.color.transfer = Some("smpte2084".to_owned());
    }
    track
}

/// `hdr10` as Dolby Vision `profile`, with BT.2020 primaries and matrix.
/// Its first RPU is of `rpu_profile`, with the enhancement layer `layer`.
/// The RPU is mapped for P5 and for P8.4, as real ones are. P5 RPUs carry
/// the IPT reshaping. The RPUs of 8.4 carry the HLG curve. The others are
/// unmapped
pub fn wide_pq_dolby_vision(
    index: u32,
    profile: DvProfile,
    rpu_profile: u8,
    layer: Option<Enhancement>,
) -> Track {
    let mut track = hdr10(index);
    if let Track::Video(v) = &mut track {
        v.hdr = HdrFormat::DolbyVision(profile);
        v.color.primaries = Some("bt2020".to_owned());
        v.color.matrix = Some("bt2020nc".to_owned());
        v.rpu = Some(RpuInfo {
            profile: rpu_profile,
            enhancement: layer,
            dm_version: 2,
            active_area: None,
            level6: None,
            mapped: rpu_profile == 5 || profile == DvProfile::P8 { compat_id: 4 },
            el_units: false,
            rpus_in_access_unit: 1,
        });
    }
    track
}

/// Makes `video` an AV1 track. Its codec ID is the one a Matroska file
/// gives AV1
pub fn as_av1_track(video: &mut VideoTrack) {
    video.common.codec = VideoCodec::Av1.probe_name().to_owned();
    video.common.codec_id = Some(VideoCodec::Av1.codec_id().to_owned());
}

/// The fixture `green-mile` with its video coded as AV1. Its record is of
/// 10.1, and its first frame carries HDR10+ at version 1 beside its RPU
pub fn green_mile_in_av1() -> MediaInfo {
    let mut green = fixture("green-mile");
    let Track::Video(video) = &mut green.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    as_av1_track(video);
    video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 1 });
    video.dovi.as_mut().expect("a record").profile = 10;
    let first_frame = video.bitstream.as_mut().expect("a first frame");
    (first_frame.hdr10plus, first_frame.hdr10plus_version) = (true, Some(1));

    green
}

/// `green_mile_in_av1` as P10.0. Its record is of 10.0, and its first RPU
/// is of profile 5, as RPUs over an IPT picture are. P5 RPUs always carry
/// a mapping
pub fn green_mile_in_p10_0() -> MediaInfo {
    let mut av1 = green_mile_in_av1();
    let Track::Video(video) = &mut av1.tracks[0] else {
        unreachable!("track 0 is the video");
    };
    video.hdr = HdrFormat::DolbyVision(DvProfile::P10 { compat_id: 0 });
    video.dovi.as_mut().expect("a record").compat_id = 0;
    let first = video.rpu.as_mut().expect("a first RPU");
    (first.profile, first.mapped) = (5, true);

    av1
}

/// The video of `green_mile_in_av1` alone, in an IVF file, as the probe
/// reads one. It has no codec ID, no track number or UID, no record and no
/// Matroska header. Its profile is the 10 its RPUs give it
pub fn green_mile_in_ivf() -> MediaInfo {
    let mut video = green_mile_in_av1().tracks.swap_remove(0);
    let common = video.common_mut().expect("the video's");
    (common.number, common.uid, common.codec_id) = (None, None, None);
    let Track::Video(probed) = &mut video else {
        unreachable!("track 0 is the video");
    };
    (probed.dovi, probed.header) = (None, None);
    probed.hdr = HdrFormat::DolbyVision(DvProfile::Other(10));
    let mut ivf = info(vec![video]);
    ivf.container.format = Some("ivf".to_owned());

    ivf
}

/// `encode` with an expert setting of `parameters`, each a name and its
/// value
pub fn expert_encode(encode: &VideoEncode, parameters: &[(&str, &str)]) -> VideoEncode {
    let parameters = (parameters.iter()).map(|(name, value)| Parameter::new(*name, *value));

    VideoEncode {
        settings: EncoderSettings::expert(EncoderParameters::new(parameters.collect())),
        ..encode.clone()
    }
}

/// How many key frames ffprobe counts in the video of `file`
pub fn key_frame_count(file: &Path) -> usize {
    let file = file.to_str().expect("a temporary path is UTF-8");
    let video = ["-v", "error", "-select_streams", "v:0"];
    let flags = ["-show_entries", "packet=flags", "-of", "csv=p=0", file];
    let (packets, _) = run_tool(&ffprobe(), &[&video[..], &flags].concat());

    (packets.lines())
        .filter(|flags| flags.starts_with('K'))
        .count()
}

/// An x265 encode at CRF 18 with the `slow` preset. The picture is
/// neither cropped nor scaled
pub fn x265_encode() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Cpu,
        settings: EncoderSettings::simple(18, Some(Preset::X265(X265Preset::Slow))),
        crop: None,
        scale: None,
        fel: None,
    }
}

/// An SVT-AV1 encode at CRF 25 with preset 4. The picture is neither
/// cropped nor scaled
pub fn svt_av1_encode() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Av1,
        settings: EncoderSettings::simple(25, Some(Preset::SvtAv1(4))),
        ..x265_encode()
    }
}

/// An NVENC encode of HEVC at CQ 22 with the `p7` preset. The picture is
/// neither cropped nor scaled
pub fn nvenc_encode() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Hevc,
        encoder: VideoEncoder::Nvenc,
        settings: EncoderSettings::simple(22, Some(Preset::Nvenc(NvencPreset::P7))),
        crop: None,
        scale: None,
        fel: None,
    }
}

/// An AMF encode of HEVC at QP 17, AMF's start. The picture is neither
/// cropped nor scaled
pub fn amf_encode() -> VideoEncode {
    VideoEncode {
        encoder: VideoEncoder::Amf,
        settings: EncoderSettings::simple(17, None),
        ..nvenc_encode()
    }
}

/// A Quick Sync encode of AV1 at ICQ 17, Quick Sync's start. The picture
/// is neither cropped nor scaled
pub fn qsv_av1_encode() -> VideoEncode {
    VideoEncode {
        codec: VideoCodec::Av1,
        encoder: VideoEncoder::Qsv,
        settings: EncoderSettings::simple(17, None),
        ..x265_encode()
    }
}

pub fn audio(index: u32) -> Track {
    Track::Audio(AudioTrack {
        common: common(index),
        channels: None,
        channel_layout: None,
        sample_rate: None,
        bit_depth: None,
        profile: None,
        spatial: SpatialAudio::None,
        extended_surround: None,
        dialnorm: None,
        first_frame: None,
        starts_with_a_frame: None,
        bytes_ahead_of_a_frame: None,
    })
}

pub fn subtitle(index: u32) -> Track {
    Track::Subtitle(SubtitleTrack {
        common: common(index),
        kind: SubtitleKind::Text,
    })
}

pub fn attachment(id: u64) -> Attachment {
    Attachment {
        id,
        filename: None,
        mimetype: None,
        size: None,
        description: None,
        uid: None,
    }
}

/// The chapters of a Matroska file: `count` of them a minute apart from 0,
/// named `Chapter 01` onwards, with the UIDs 1 onwards
pub fn numbered_chapters(count: u64) -> SourceChapters {
    let chapters = (0..count).map(|place| SourceChapter {
        uid: Some(place + 1),
        nanos: place * 60_000_000_000,
        name: format!("Chapter {:02}", place + 1),
    });

    SourceChapters::Plain(chapters.collect())
}

/// What a read gives of a chapter file that states `chapters`, each by its
/// start in seconds and its name
pub fn chapter_file(chapters: &[(u64, &str)]) -> ChapterFile {
    let row = |(secs, name): &(u64, &str)| muxkit::ChapterRow {
        uid: None,
        start: std::time::Duration::from_secs(*secs),
        name: (*name).to_owned(),
    };
    let rows: Vec<muxkit::ChapterRow> = chapters.iter().map(row).collect();

    ChapterFile {
        chapters: muxkit::Chapters::of_rows(None, &rows).unwrap(),
    }
}

/// What a read gives of a chapter file whose chapters are no plain list:
/// two editions with one chapter each
pub fn chapter_file_of_two_editions() -> ChapterFile {
    use muxkit::id;
    use muxkit::testing::Element;

    let atom = Element::Master(
        id::CHAPTER_ATOM,
        vec![
            Element::uint(id::CHAPTER_UID, 1),
            Element::uint(id::CHAPTER_TIME_START, 0),
        ],
    );
    let edition = Element::Master(id::EDITION_ENTRY, vec![atom]);
    let chapters = Element::Master(id::CHAPTERS, vec![edition.clone(), edition]);

    ChapterFile {
        chapters: muxkit::Chapters::from_source(&chapters.data()).unwrap(),
    }
}

pub fn info(tracks: Vec<Track>) -> MediaInfo {
    MediaInfo {
        chapters: SourceChapters::None,
        container: ContainerInfo::default(),
        tracks,
        attachments: Vec::new(),
    }
}

/// What remuxkit's MP4 reader says of a track it times from 0, whose
/// extraction it answers with `extraction`. It gives the track no end. The
/// track is not HEVC or AV1 video, so the other features are refused
pub fn mp4_extraction_facts(extraction: Mp4Answer) -> Mp4Facts {
    let refused = Mp4Answer::Refused(Mp4Refusal::NotHevcOrAv1);

    Mp4Facts {
        start_nanos: Some(0),
        first_block_nanos: Some(0),
        end_nanos: None,
        timed: true,
        extraction,
        pass: refused,
        carry: refused,
        bake: refused,
        table_mismatch: None,
        uncarried: None,
        enabled: true,
        language_stated: true,
    }
}

/// `probe` as the probe gives an MP4 file that remuxkit's MP4 reader reads.
/// Each track keeps its number as its track_ID. A track without the
/// reader's facts gets `mp4_extraction_facts` of a served extraction
pub fn read_as_mp4(probe: &mut MediaInfo) {
    probe.container.format = Some("mov,mp4,m4a,3gp,3g2,mj2".to_owned());
    for common in probe.tracks.iter_mut().filter_map(Track::common_mut) {
        let served = mp4_extraction_facts(Mp4Answer::Served);
        common.mp4.get_or_insert(served);
    }
}

/// What remuxkit's MP4 reader says of an HEVC or AV1 video track it times
/// from 0, and serves for its extraction and for the pass. The carry and
/// the bake keep `mp4_extraction_facts`'s refusal
pub fn mp4_pass_facts() -> Mp4Facts {
    Mp4Facts {
        pass: Mp4Answer::Served,
        ..mp4_extraction_facts(Mp4Answer::Served)
    }
}

/// What remuxkit's MP4 reader says of an HEVC or AV1 video track it times
/// from 0, and serves for its extraction and for the pass. The track's
/// edit list starts the media after its first frame. So the reader refuses
/// the carry to an encode that reads the file itself. The bake keeps
/// `mp4_extraction_facts`'s refusal
pub fn mp4_cut_facts() -> Mp4Facts {
    let cut = Mp4Refusal::CarryEdit(CarryEditRefusal::MovedStart);

    Mp4Facts {
        carry: Mp4Answer::Refused(cut),
        ..mp4_pass_facts()
    }
}

/// What remuxkit's MP4 reader says of an HEVC or AV1 video track it times
/// from 0, and serves for its extraction, the pass and the carry. The bake
/// keeps `mp4_extraction_facts`'s refusal
pub fn mp4_carry_facts() -> Mp4Facts {
    Mp4Facts {
        carry: Mp4Answer::Served,
        ..mp4_pass_facts()
    }
}

/// What remuxkit's MP4 reader says of a profile 7 HEVC video track with
/// both layers, which it times from 0 and serves for every feature
pub fn mp4_bake_facts() -> Mp4Facts {
    Mp4Facts {
        bake: Mp4Answer::Served,
        ..mp4_carry_facts()
    }
}

/// What remuxkit's MP4 reader says of `mp4_bake_facts`'s track behind an
/// empty edit. ffmpeg's encode would not keep the reader's times, so the
/// reader refuses the track the carry. It serves the bake
pub fn mp4_bake_facts_behind_an_empty_edit() -> Mp4Facts {
    let empty_edit = Mp4Refusal::CarryEdit(CarryEditRefusal::EmptyEdit);

    Mp4Facts {
        carry: Mp4Answer::Refused(empty_edit),
        ..mp4_bake_facts()
    }
}

/// `info` of a Matroska file whose tracks have their numbers and UIDs. The
/// track at index `n` is number `n + 1` with UID `n + 101`
pub fn matroska_info(tracks: Vec<Track>) -> MediaInfo {
    let mut info = info(tracks);
    info.container.format = Some("matroska,webm".to_owned());
    give_tracks_numbers_and_uids(&mut info);

    info
}

/// `info` of a Matroska file as remuxkit's muxer reads one: each track is
/// numbered by its place, from 1. Each track keeps its UID
pub fn numbered_matroska_info(tracks: Vec<Track>) -> MediaInfo {
    let mut info = info(tracks);
    info.container.format = Some("matroska,webm".to_owned());
    for common in info.tracks.iter_mut().filter_map(Track::common_mut) {
        common.number = Some(u64::from(common.index) + 1);
    }

    info
}

/// Gives each track of `info` its number and UID, as the probe gives those
/// of a Matroska file. The track at index `n` is number `n + 1` with UID
/// `n + 101`
pub fn give_tracks_numbers_and_uids(info: &mut MediaInfo) {
    for track in &mut info.tracks {
        if let Some(common) = track.common_mut() {
            common.number = Some(u64::from(common.index) + 1);
            common.uid = Some(u64::from(common.index) + 101);
        }
    }
}

/// A job on `input` alone, with no metadata files
pub fn plan_context(input: &MediaInfo) -> PlanContext {
    PlanContext {
        sources: vec![input.clone()],
        ..PlanContext::default()
    }
}

/// One of the recorded tool outputs under `tests/fixtures`, see its README
pub fn fixture_doc(name: &str, doc: &str) -> Vec<u8> {
    let path = fixture_path(name, &format!("{doc}.json"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

fn fixture_path(name: &str, file: &str) -> String {
    format!(
        "{}/tests/fixtures/{name}/{file}",
        env!("CARGO_MANIFEST_DIR")
    )
}

/// A clip of `tests/fixtures/dolby-vision`, or a file dovi_tool or
/// hdr10plus_tool wrote of one, see the fixtures' README
pub fn dolby_vision_fixture(file: &str) -> PathBuf {
    fixture_path("dolby-vision", file).into()
}

/// A recorded fixture assembled as `probe_with` would from the live tools
pub fn fixture(name: &str) -> MediaInfo {
    // the first RPU NAL is recorded for the Dolby Vision sources only
    let rpu = std::fs::read(fixture_path(name, "rpu.bin")).ok();
    probe::assemble(
        &fixture_doc(name, "metadata"),
        &[Some(&fixture_doc(name, "frames"))],
        Some(&fixture_doc(name, "identify")),
        &fixture_audio_frames(name),
        &[rpu.as_deref()],
    )
    .expect("fixture assembles")
}

/// The first frames of a fixture's audio tracks. `audio-N.bin` holds those
/// of its `N`th audio track
fn fixture_audio_frames(name: &str) -> Vec<Option<Vec<u8>>> {
    let dir = fixture_path(name, "");
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("reading {dir}: {e}"));
    let recorded: Vec<usize> = (entries.flatten())
        .filter_map(|entry| {
            let file = entry.file_name().into_string().ok()?;
            file.strip_prefix("audio-")?
                .strip_suffix(".bin")?
                .parse()
                .ok()
        })
        .collect();
    let read = |nth: usize| std::fs::read(fixture_path(name, &format!("audio-{nth}.bin"))).ok();

    (0..recorded.iter().max().map_or(0, |last| last + 1))
        .map(read)
        .collect()
}

/// The first RPU NAL of a fixture's video, header included, no start code
pub fn rpu_nal(name: &str) -> NalBuf {
    let path = fixture_path(name, "rpu.bin");
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// `nals` as an Annex B stream, each behind a four-byte start code
pub fn annex_b(nals: &[Nal]) -> StreamBuf {
    let mut out = Vec::new();
    for nal in nals {
        out.extend([0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// The bytes of an RPU file of the RPU NALs `rpus`
pub fn rpu_file_of(rpus: &[NalBuf]) -> StreamBuf {
    let rpus: Vec<Nal> = (rpus.iter())
        .map(|rpu| &rpu[crate::dovi::RPU_NAL_HEADER.len()..])
        .collect();

    annex_b(&rpus)
}

/// A pass over the video track `track` of `input`, stored as `format`. It
/// changes nothing, and writes no stream and no metadata file
#[cfg(test)]
pub(crate) fn reading_pass(
    input: PathBuf,
    format: crate::dovi::StreamFormat,
    track: Option<u64>,
) -> crate::dovi::Conversion {
    crate::dovi::Conversion {
        input,
        format,
        track,
        moved_nanos: 0,
        name: "video #0".to_owned(),
        output: None,
        output_format: crate::dovi::StreamFormat::Raw,
        mappings: muxkit::MappingEdits::default(),
        frame_rate: None,
        picture: None,
        dolby_vision: None,
        hdr10plus: None,
        rpu_in: None,
        hdr10plus_in: None,
        rpu_out: None,
        hdr10plus_out: None,
        generate: None,
        injects: false,
    }
}

/// The NAL units of an Annex B stream, without their start codes
pub fn nals(stream: Stream<'_>) -> Vec<Nal<'_>> {
    let starts: Vec<usize> = (0..stream.len().saturating_sub(2))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, &at)| {
            let end = starts.get(n + 1).map_or(stream.len(), |&next| {
                // the zero in front of a four-byte start code is the code's
                if next > 0 && stream[next - 1] == 0 {
                    next - 1
                } else {
                    next
                }
            });
            &stream[at + 3..end]
        })
        .collect()
}

/// One frame of hdr10plus_tool's JSON, its AverageRGB `average`
pub fn hdr10plus_frame(average: u32) -> String {
    format!(
        r#"{{
            "LuminanceParameters": {{
                "AverageRGB": {average},
                "LuminanceDistributions": {{
                    "DistributionIndex": [1, 5, 10, 25, 50, 75, 90, 95, 99],
                    "DistributionValues": [10, 20, 30, 40, 50, 60, 70, 80, 90]
                }},
                "MaxScl": [4000, 3900, 3800]
            }},
            "NumberOfWindows": 1,
            "TargetedSystemDisplayMaximumLuminance": 0,
            "SceneFrameIndex": 0,
            "SceneId": 0,
            "SequenceFrameIndex": 0
        }}"#
    )
}

/// hdr10plus_tool's JSON of `frames`
pub fn hdr10plus_json(frames: &[String]) -> String {
    format!(
        r#"{{
            "JSONInfo": {{"HDR10plusProfile": "A", "Version": "1.0"}},
            "SceneInfo": [{}],
            "SceneInfoSummary": {{"SceneFirstFrameIndex": [0], "SceneFrameNumbers": [{}]}},
            "ToolInfo": {{"Tool": "test", "Version": "0"}}
        }}"#,
        frames.join(", "),
        frames.len()
    )
}

/// The AverageRGB of each frame of the HDR10+ JSON at `path`
pub fn hdr10plus_json_averages(path: &Path) -> Vec<u32> {
    let root = MetadataJsonRoot::from_file(path).unwrap();

    (root.scene_info.iter())
        .map(|frame| frame.luminance_parameters.average_rgb)
        .collect()
}

/// The SEI prefix NAL of `hdr10plus_frame(average)`
pub fn hdr10plus_sei(average: u32) -> NalBuf {
    hdr10plus_nal(&hdr10plus_frame(average))
}

/// The SEI prefix NAL of one frame of hdr10plus_tool's JSON
pub fn hdr10plus_nal(frame: &str) -> NalBuf {
    let frame = serde_json::from_str(frame).expect("a frame");
    hdr10plus::hevc::encode_hevc_from_json(&frame, true).expect("an encoded frame")
}

/// A PNG signature and IHDR chunk: all a header read looks at
pub fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend(13u32.to_be_bytes());
    bytes.extend(b"IHDR");
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0]); // depth, colour type, compression, filter, interlace
    bytes
}

/// A JPEG start-of-image and frame header, padded past what a format
/// sniff reads
pub fn jpeg_header(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    bytes.extend(height.to_be_bytes());
    bytes.extend(width.to_be_bytes());
    bytes.resize(32, 0);
    bytes
}

pub fn png_file(dir: &Path, name: &str, width: u32, height: u32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, png_header(width, height)).unwrap();
    path
}

pub fn jpeg_file(dir: &Path, name: &str, width: u16, height: u16) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, jpeg_header(width, height)).unwrap();
    path
}
