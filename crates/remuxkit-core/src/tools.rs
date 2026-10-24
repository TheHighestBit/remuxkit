use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use tokio::process::Command;

pub use remuxkit_ffmpeg::LinkedTool;

use crate::backends::ffmpeg::{
    hardware_decoder, survey_devices, unlisted_gpu, vulkan_decoder_name,
};
use crate::backends::{
    TOOL_TIMEOUT, blocking_command, blocking_linked_command, command, linked_command, output_within,
};
use crate::error::Error;
use crate::spec::{QualityScale, VideoCodec, VideoEncoder};

/// How remuxkit starts each tool. Construct one at startup and call
/// [`Tools::verify`] before anything else. The `backends` start the tools
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: ToolProgram,
    pub ffmpeg: ToolProgram,
    pub mkvmerge: PathBuf,
    pub mkvpropedit: PathBuf,
    pub mkvextract: PathBuf,
    pub mediainfo: PathBuf,
    /// What decodes the picture of a measured, an encoded or a baked track
    pub decode_on: DecodeOn,
    /// The GPU each hardware encoder runs on, by any part of its name. An
    /// encoder left out runs on its default GPU
    pub encode_gpus: BTreeMap<VideoEncoder, String>,
}

/// What decodes a video track's picture. It also picks the GPU that
/// measures HDR10+
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DecodeOn {
    /// The first discrete GPU in ffmpeg's Vulkan listing, else the first
    /// GPU. When its Vulkan decodes no HEVC, the platform's own hardware
    /// API. Without that, the CPU
    #[default]
    Default,
    /// ffmpeg's software decoder. The CPU kernel measures HDR10+
    Cpu,
    /// The GPU ffmpeg's Vulkan lists by this name, ignoring case. Else the
    /// GPU whose name holds it. When several names hold it, they must be
    /// twins, and the first is picked
    Gpu(String),
}

/// How remuxkit starts ffmpeg or ffprobe
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolProgram {
    /// An executable that carries ffmpeg's tools. Its first argument picks
    /// the tool it runs. It is the running binary, or the bundle's helper
    /// in tests
    Linked { exe: PathBuf, tool: LinkedTool },
    /// A program of its own. Tests start their fakes of ffmpeg this way
    External(PathBuf),
}

impl ToolProgram {
    /// The tool as a command, with stdin null. Dropping the child kills it
    pub fn command(&self) -> Command {
        match self {
            ToolProgram::Linked { exe, tool } => linked_command(exe, *tool),
            ToolProgram::External(program) => command(program),
        }
    }

    /// The tool as a command for a blocking thread
    pub fn blocking_command(&self) -> std::process::Command {
        match self {
            ToolProgram::Linked { exe, tool } => blocking_linked_command(exe, *tool),
            ToolProgram::External(program) => blocking_command(program),
        }
    }
}

impl Default for Tools {
    /// ffmpeg and ffprobe linked into the running binary. Every other tool
    /// is resolved from `PATH`
    fn default() -> Self {
        Tools::with_linked_tools(|name| name.into())
    }
}

impl Tools {
    /// ffmpeg and ffprobe linked into the running binary. Each other tool
    /// is found in a `tools` directory next to the running binary (the
    /// shipped layout), then in a `tools` directory under the current
    /// directory (the dev layout), then on `PATH`.
    ///
    /// A binary that calls it must call
    /// `remuxkit_ffmpeg::run_tool_if_selected` first in `main`. Without
    /// that call, each tool start runs the whole binary again
    pub fn discover() -> Tools {
        Tools::with_linked_tools(locate)
    }

    /// ffmpeg and ffprobe linked into the running binary, and each other
    /// tool at the path `find` gives for its name. When the running
    /// binary's path cannot be read, ffmpeg and ffprobe get an empty path.
    /// A tool with an empty path fails to start
    fn with_linked_tools(find: impl Fn(&str) -> PathBuf) -> Tools {
        let exe = std::env::current_exe().unwrap_or_default();
        let linked = |tool| ToolProgram::Linked {
            exe: exe.clone(),
            tool,
        };

        Tools {
            ffprobe: linked(LinkedTool::Ffprobe),
            ffmpeg: linked(LinkedTool::Ffmpeg),
            mkvmerge: find("mkvmerge"),
            mkvpropedit: find("mkvpropedit"),
            mkvextract: find("mkvextract"),
            mediainfo: find("mediainfo"),
            decode_on: DecodeOn::Default,
            encode_gpus: BTreeMap::new(),
        }
    }

    /// Checks that each tool starts. One start of ffmpeg checks ffprobe too
    /// when one executable carries both
    pub async fn verify(&self) -> Result<(), Error> {
        check_version(&self.ffmpeg, "ffmpeg").await?;
        if !one_executable(&self.ffmpeg, &self.ffprobe) {
            check_version(&self.ffprobe, "ffprobe").await?;
        }
        check(&self.mkvmerge, "mkvmerge", &["--version"]).await?;
        check(&self.mkvpropedit, "mkvpropedit", &["--version"]).await?;
        check(&self.mkvextract, "mkvextract", &["--version"]).await?;
        check(&self.mediainfo, "mediainfo", &["--Version"]).await?;
        if let DecodeOn::Gpu(gpu) = &self.decode_on {
            check_decode_gpu(&self.ffmpeg, gpu).await?;
        }

        check_encode_gpus(&self.ffmpeg, &self.encode_gpus).await
    }

    /// What this machine decodes and encodes on, from one survey of its
    /// GPUs. It runs a one-frame trial of each encoder on each GPU, and a
    /// two-frame decode trial of each GPU that decodes HEVC through Vulkan
    pub async fn devices(&self) -> Devices {
        let ffmpeg = self.ffmpeg.clone();
        tokio::task::spawn_blocking(move || survey_devices(&ffmpeg, &AtomicBool::new(false)))
            .await
            .unwrap_or_default()
    }
}

/// The encoders remuxkit runs on this platform. The CPU comes first, then
/// the GPU encoders in the order the survey tries them
pub fn platform_encoders() -> Vec<VideoEncoder> {
    let gpu = crate::backends::ffmpeg::platform_gpu_encoders();

    std::iter::once(VideoEncoder::Cpu)
        .chain(gpu.iter().copied())
        .collect()
}

/// How a job names the decoder of this platform's own hardware API, such
/// as `VideoToolbox`. `DecodeOn::Default` decodes on it when no
/// [`DecodeGpu`] has `decodes_by_default` set and
/// [`Devices::platform_decoder_refusal`] is `None`. The CPU decodes in its
/// place when a job finds that it does not open. `CPU` on a platform
/// without such an API
pub fn platform_decoder_name() -> &'static str {
    crate::backends::ffmpeg::platform_decoder_name()
}

/// A GPU that decodes HEVC through Vulkan
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeGpu {
    /// The GPU's name, as `DecodeOn::Gpu` takes it
    pub name: String,
    /// Whether a decode runs on it with `DecodeOn::Default`
    pub decodes_by_default: bool,
}

impl DecodeGpu {
    /// How a frontend lists the GPU: `NVIDIA GeForce RTX 3090 (Vulkan)`. It
    /// is also how a job names a decode on the GPU
    pub fn label(&self) -> String {
        vulkan_decoder_name(&self.name)
    }
}

/// A GPU whose Vulkan has what HEVC is decoded with, and that decodes no
/// HEVC here
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedDecodeGpu {
    /// The GPU's name, as the survey lists it
    pub name: String,
    /// Why no decode runs on it, such as its trial giving wrong frames
    pub reason: String,
}

impl RefusedDecodeGpu {
    /// How a frontend lists the GPU, as [`DecodeGpu::label`] does
    pub fn label(&self) -> String {
        vulkan_decoder_name(&self.name)
    }
}

/// What this machine decodes and encodes on. One survey makes it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Devices {
    pub decode_gpus: Vec<DecodeGpu>,
    /// Each GPU whose Vulkan has what HEVC is decoded with, but that
    /// decodes no HEVC here, with the reason. `DecodeOn::Default` passes
    /// over it
    pub refused_decode_gpus: Vec<RefusedDecodeGpu>,
    /// Each GPU and encoder whose one-frame trial of HEVC passed. The GPUs
    /// come in the order of the survey's listing
    pub encode: Vec<EncodeDevice>,
    /// Each GPU and encoder that cannot encode here, with the reason
    pub refused: Vec<RefusedEncode>,
    /// Why the platform's own hardware decoder does not decode here.
    /// [`platform_decoder_name`] gives its name. `None` when no reason is
    /// known. A missing library or device is set even when a GPU decodes
    /// by default. The decoder's trial runs only when none does
    pub platform_decoder_refusal: Option<String>,
}

/// A GPU and an encoder whose one-frame trial of HEVC passed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeDevice {
    /// The GPU's name, as `Tools::encode_gpus` takes it. `None` for
    /// VideoToolbox, which picks its own
    pub gpu: Option<String>,
    pub encoder: VideoEncoder,
    /// The codecs whose trial passed, HEVC first, each on its scale
    pub codecs: Vec<DeviceCodec>,
    /// The codecs refused on this GPU after HEVC's trial passed, each with
    /// the reason. A driver or a runtime may lift the refusal. A codec the
    /// survey does not try on the GPU has no entry
    pub refused_codecs: Vec<RefusedCodec>,
    /// Whether a job runs `encoder` on this GPU when `Tools::encode_gpus`
    /// names none for it
    pub encodes_by_default: bool,
}

impl EncodeDevice {
    /// Whether the encoder encodes `codec` on this GPU
    pub fn encodes(&self, codec: VideoCodec) -> bool {
        self.codecs.iter().any(|encoded| encoded.codec == codec)
    }

    /// The scale of the encoder's quality for `codec` on this GPU. `None`
    /// for a codec it does not encode here
    pub fn quality_scale(&self, codec: VideoCodec) -> Option<&QualityScale> {
        (self.codecs.iter())
            .find(|encoded| encoded.codec == codec)
            .map(|encoded| &encoded.quality_scale)
    }
}

/// A codec whose trial passed on a GPU and an encoder
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCodec {
    pub codec: VideoCodec,
    /// The scale of the encoder's quality on the GPU. VA-API's scale for
    /// HEVC depends on the GPU's vendor
    pub quality_scale: QualityScale,
}

impl DeviceCodec {
    /// `codec` on `encoder`'s own scale
    pub fn own(encoder: VideoEncoder, codec: VideoCodec) -> DeviceCodec {
        DeviceCodec {
            codec,
            quality_scale: encoder.quality_scale(codec),
        }
    }
}

/// A codec refused on a GPU whose encoder encodes HEVC there
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedCodec {
    pub codec: VideoCodec,
    /// Why the encoder does not encode the codec on the GPU, from ffmpeg's
    /// log of its trial
    pub reason: String,
}

/// A GPU and an encoder that cannot encode here
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedEncode {
    /// The GPU's name, as `Tools::encode_gpus` takes it. `None` for
    /// VideoToolbox, which picks its own
    pub gpu: Option<String>,
    pub encoder: VideoEncoder,
    /// Why the encoder cannot encode on the GPU, from ffmpeg's log of the
    /// trial. Else why no trial ran
    pub reason: String,
    /// Whether the encoder is made by the GPU's vendor, or is a common API.
    /// A driver or a runtime may then lift the refusal. NVENC on an AMD GPU
    /// never fits
    pub encoder_fits_gpu: bool,
}

/// Fails when `ffmpeg` cannot decode on the GPU named `gpu`. A probe that
/// panicked leaves the question to the measurement
async fn check_decode_gpu(ffmpeg: &ToolProgram, gpu: &str) -> Result<(), Error> {
    let (ffmpeg, gpu) = (ffmpeg.clone(), gpu.to_owned());
    let chosen = tokio::task::spawn_blocking(move || {
        hardware_decoder(&ffmpeg, &DecodeOn::Gpu(gpu), &AtomicBool::new(false)).map(drop)
    })
    .await;

    match chosen {
        Ok(Err(reason)) => Err(Error::DecodeGpu { reason }),
        Ok(Ok(())) | Err(_) => Ok(()),
    }
}

/// Fails when `ffmpeg` lists no GPU by a name `encode_gpus` holds. Whether
/// the GPU runs its encoder shows when the encode starts. A listing that
/// panicked leaves the question to the encode
async fn check_encode_gpus(
    ffmpeg: &ToolProgram,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
) -> Result<(), Error> {
    let (ffmpeg, named) = (ffmpeg.clone(), encode_gpus.clone());
    let unlisted = tokio::task::spawn_blocking(move || {
        let names: Vec<&str> = named.values().map(String::as_str).collect();
        let (at, reason) = unlisted_gpu(&ffmpeg, &names, &AtomicBool::new(false))?;
        let encoder = named.keys().nth(at).copied()?;
        Some((encoder, reason))
    })
    .await;

    match unlisted {
        Ok(Some((encoder, reason))) => Err(Error::EncodeGpu { encoder, reason }),
        Ok(None) | Err(_) => Ok(()),
    }
}

fn locate(name: &str) -> PathBuf {
    let dirs = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("tools")))
        .into_iter()
        .chain(std::iter::once(PathBuf::from("tools")));

    locate_in(dirs, name)
}

/// First `dirs` entry containing the tool wins; bare name (resolved via
/// `PATH` at spawn time) otherwise
fn locate_in(dirs: impl IntoIterator<Item = PathBuf>, name: &str) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);

    for dir in dirs {
        let path = dir.join(&file);
        if path.is_file() {
            return std::path::absolute(&path).unwrap_or(path);
        }
    }

    name.into()
}

async fn check(path: &Path, tool: &'static str, args: &[&str]) -> Result<(), Error> {
    let mut cmd = command(path);
    cmd.args(args);
    run_to_success(cmd)
        .await
        .map_err(|source| Error::ToolUnavailable {
            tool,
            path: path.to_owned(),
            source,
        })
}

/// Fails unless `program`, which runs `tool`, exits with success from
/// `-version`
async fn check_version(program: &ToolProgram, tool: &'static str) -> Result<(), Error> {
    let mut cmd = program.command();
    cmd.arg("-version");
    run_to_success(cmd).await.map_err(|source| match program {
        ToolProgram::Linked { exe, .. } => Error::LinkedToolUnavailable {
            tool,
            // an empty path stands for a running binary whose path could
            // not be read
            source: if exe.as_os_str().is_empty() {
                std::env::current_exe().err().or(source)
            } else {
                source
            },
        },
        ToolProgram::External(path) => Error::ToolUnavailable {
            tool,
            path: path.clone(),
            source,
        },
    })
}

/// Whether `a` and `b` are tools linked into one executable
fn one_executable(a: &ToolProgram, b: &ToolProgram) -> bool {
    match (a, b) {
        (ToolProgram::Linked { exe: a, .. }, ToolProgram::Linked { exe: b, .. }) => a == b,
        _ => false,
    }
}

/// Fails unless `cmd` exits with success within `TOOL_TIMEOUT`. The error
/// holds why `cmd` did not start or did not finish. It is `None` when
/// `cmd` exited with a failure
async fn run_to_success(mut cmd: Command) -> Result<(), Option<std::io::Error>> {
    let output = output_within(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| Some(std::io::ErrorKind::TimedOut.into()))?
        .map_err(Some)?;

    if output.status.success() {
        Ok(())
    } else {
        Err(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verify_fails_for_missing_tool() {
        let tools = Tools {
            // the test binary cannot start itself as ffmpeg
            ffmpeg: crate::testing::ffmpeg(),
            ffprobe: ToolProgram::External("definitely-not-a-real-ffprobe".into()),
            ..Default::default()
        };

        match tools.verify().await {
            Err(Error::ToolUnavailable { tool, .. }) => assert_eq!(tool, "ffprobe"),
            other => panic!("expected ToolUnavailable, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn verify_fails_for_a_linked_ffmpeg_that_does_not_start() {
        let tools = Tools {
            ffmpeg: ToolProgram::Linked {
                exe: "definitely-not-a-real-remuxkit".into(),
                tool: LinkedTool::Ffmpeg,
            },
            ..Default::default()
        };

        match tools.verify().await {
            Err(Error::LinkedToolUnavailable { tool, .. }) => assert_eq!(tool, "ffmpeg"),
            other => panic!("expected LinkedToolUnavailable, got: {other:?}"),
        }
    }

    #[test]
    fn locate_prefers_tools_dir() {
        let dir = std::env::temp_dir().join("remuxkit-locate-test");
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("fakeprobe{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.join(&file), b"").unwrap();

        let found = locate_in([dir.clone()], "fakeprobe");
        assert_eq!(found, dir.join(&file));
        assert!(found.is_absolute());

        assert_eq!(
            locate_in([dir], "missing-tool"),
            PathBuf::from("missing-tool"),
            "falls back to PATH resolution"
        );
    }
}
