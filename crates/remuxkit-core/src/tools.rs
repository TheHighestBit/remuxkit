use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use tokio::process::Command;

use crate::backends::ffmpeg::{hardware_decoder, survey_devices, unlisted_gpu};
use crate::backends::{TOOL_TIMEOUT, command, output_within};
use crate::error::Error;
use crate::spec::{AudioCodec, QualityScale, VideoCodec, VideoEncoder};

/// Where the external binaries are. Construct one at startup and call
/// [`Tools::verify`] before doing anything else; the `backends` run them
#[derive(Debug, Clone)]
pub struct Tools {
    pub ffprobe: PathBuf,
    pub ffmpeg: PathBuf,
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

/// What decodes a video track's picture
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DecodeOn {
    /// The first discrete GPU in ffmpeg's Vulkan listing, else the first
    /// GPU. When its Vulkan decodes no HEVC, the platform's own hardware
    /// API. Without that, the CPU
    #[default]
    Default,
    /// ffmpeg's software decoder
    Cpu,
    /// The GPU ffmpeg's Vulkan lists by this name, ignoring case. Else the
    /// GPU whose name holds it. When several names hold it, they must be
    /// twins, and the first is picked
    Gpu(String),
}

impl Default for Tools {
    /// Resolve every tool from `PATH`
    fn default() -> Self {
        Tools {
            ffprobe: "ffprobe".into(),
            ffmpeg: "ffmpeg".into(),
            mkvmerge: "mkvmerge".into(),
            mkvpropedit: "mkvpropedit".into(),
            mkvextract: "mkvextract".into(),
            mediainfo: "mediainfo".into(),
            decode_on: DecodeOn::Default,
            encode_gpus: BTreeMap::new(),
        }
    }
}

impl Tools {
    /// Locate each tool with the standard policy: a `tools` directory next
    /// to the running executable (the shipped layout), then a `tools`
    /// directory under the current directory (the dev layout), then `PATH`.
    ///
    /// Explicit user-provided paths take precedence over all of thi
    pub fn discover() -> Tools {
        Tools {
            ffprobe: locate("ffprobe"),
            ffmpeg: locate("ffmpeg"),
            mkvmerge: locate("mkvmerge"),
            mkvpropedit: locate("mkvpropedit"),
            mkvextract: locate("mkvextract"),
            mediainfo: locate("mediainfo"),
            decode_on: DecodeOn::Default,
            encode_gpus: BTreeMap::new(),
        }
    }

    /// Check that every tool can actually be launched, and that ffmpeg
    /// has every encoder and filter an encode can ask for
    pub async fn verify(&self) -> Result<(), Error> {
        check(&self.ffprobe, "ffprobe", &["-version"]).await?;
        let mut listing = command(&self.ffmpeg);
        listing.args(["-hide_banner", "-encoders"]);
        check_encoders(listing, &self.ffmpeg).await?;
        let mut listing = command(&self.ffmpeg);
        listing.args(["-hide_banner", "-filters"]);
        check_filters(listing, &self.ffmpeg).await?;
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
    /// GPUs. It runs a one-frame trial of each encoder on each GPU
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
/// [`DecodeGpu`] has `decodes_by_default` set. `CPU` on a platform without
/// such an API
pub fn platform_decoder_name() -> &'static str {
    crate::backends::ffmpeg::platform_decoder_name()
}

/// A GPU a measured track can decode on
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeGpu {
    /// The GPU's name, as `DecodeOn::Gpu` takes it
    pub name: String,
    /// Whether a decode runs on it with `DecodeOn::Default`
    pub decodes_by_default: bool,
}

/// What this machine decodes and encodes on. One survey makes it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Devices {
    pub decode_gpus: Vec<DecodeGpu>,
    /// Each GPU and encoder whose one-frame trial passed. The GPUs come in
    /// the order of the survey's listing
    pub encode: Vec<EncodeDevice>,
    /// Each GPU and encoder that cannot encode here, with the reason
    pub refused: Vec<RefusedEncode>,
}

/// A GPU and an encoder whose one-frame trial passed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeDevice {
    /// The GPU's name, as `Tools::encode_gpus` takes it. `None` for
    /// VideoToolbox, which picks its own
    pub gpu: Option<String>,
    pub encoder: VideoEncoder,
    /// The codecs whose trial passed. HEVC alone in the first round
    pub codecs: Vec<VideoCodec>,
    /// The scale of the encoder's quality on this GPU, for HEVC. VA-API's
    /// scale depends on the GPU's vendor
    pub quality_scale: QualityScale,
    /// Whether a job runs `encoder` on this GPU when `Tools::encode_gpus`
    /// names none for it
    pub encodes_by_default: bool,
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

/// Fails when ffmpeg at `ffmpeg` cannot decode on the GPU named `gpu`. A
/// probe that panicked leaves the question to the measurement
async fn check_decode_gpu(ffmpeg: &Path, gpu: &str) -> Result<(), Error> {
    let (ffmpeg, gpu) = (ffmpeg.to_owned(), gpu.to_owned());
    let chosen = tokio::task::spawn_blocking(move || {
        hardware_decoder(&ffmpeg, &DecodeOn::Gpu(gpu), &AtomicBool::new(false)).map(drop)
    })
    .await;

    match chosen {
        Ok(Err(reason)) => Err(Error::DecodeGpu { reason }),
        Ok(Ok(())) | Err(_) => Ok(()),
    }
}

/// Fails when ffmpeg at `ffmpeg` lists no GPU by a name `encode_gpus`
/// holds. Whether the GPU runs its encoder shows when the encode starts. A
/// listing that panicked leaves the question to the encode
async fn check_encode_gpus(
    ffmpeg: &Path,
    encode_gpus: &BTreeMap<VideoEncoder, String>,
) -> Result<(), Error> {
    let (ffmpeg, named) = (ffmpeg.to_owned(), encode_gpus.clone());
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
    launch(cmd, path, tool).await.map(drop)
}

/// The stdout of `cmd`, which launches `tool` at `path`
async fn launch(mut cmd: Command, path: &Path, tool: &'static str) -> Result<Vec<u8>, Error> {
    let unavailable = |source| Error::ToolUnavailable {
        tool,
        path: path.to_owned(),
        source,
    };

    let output = output_within(TOOL_TIMEOUT, &mut cmd)
        .await
        .map_err(|_| unavailable(Some(std::io::ErrorKind::TimedOut.into())))?
        .map_err(|e| unavailable(Some(e)))?;

    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(unavailable(None))
    }
}

/// Fails unless `listing`, the `-encoders` run of the ffmpeg at `path`,
/// names the encoder of every [`AudioCodec`] and every [`VideoCodec`]
async fn check_encoders(listing: Command, path: &Path) -> Result<(), Error> {
    let listing = launch(listing, path, "ffmpeg").await?;
    let encoders = missing_encoders(&String::from_utf8_lossy(&listing));
    if encoders.is_empty() {
        Ok(())
    } else {
        Err(Error::EncodersMissing {
            path: path.to_owned(),
            encoders,
        })
    }
}

/// The filters an encode runs that a build of ffmpeg may leave out.
/// zscale comes with the zimg library, which Homebrew's ffmpeg lacks
const OPTIONAL_FILTERS: [&str; 1] = ["zscale"];

/// Fails unless `listing`, the `-filters` run of the ffmpeg at `path`,
/// names every filter of [`OPTIONAL_FILTERS`]
async fn check_filters(listing: Command, path: &Path) -> Result<(), Error> {
    let listing = launch(listing, path, "ffmpeg").await?;
    let filters = missing_filters(&String::from_utf8_lossy(&listing));
    if filters.is_empty() {
        Ok(())
    } else {
        Err(Error::FiltersMissing {
            path: path.to_owned(),
            filters,
        })
    }
}

/// The filters of [`OPTIONAL_FILTERS`] that `listing` lacks. A filter's
/// line holds its flags, its name, its pads and its description
fn missing_filters(listing: &str) -> Vec<&'static str> {
    let listed: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .collect();

    OPTIONAL_FILTERS
        .into_iter()
        .filter(|name| !listed.contains(name))
        .collect()
}

/// The audio encoders and the CPU video encoders that `listing` lacks.
/// The listing is a legend that ends at a line of dashes, then a line for
/// each encoder: its flags, its name and its description. A name is matched
/// whole, since `opus` and `ac3_fixed` are encoders of their own
fn missing_encoders(listing: &str) -> Vec<&'static str> {
    let listed: Vec<&str> = listing
        .lines()
        .skip_while(|line| line.trim() != "------")
        .filter_map(|line| line.split_whitespace().nth(1))
        .collect();

    let audio = AudioCodec::ALL.map(AudioCodec::encoder);
    let video = VideoCodec::ALL.map(|codec| VideoEncoder::Cpu.ffmpeg_encoder(codec));
    let asked = audio.into_iter().chain(video.into_iter().flatten());

    asked.filter(|name| !listed.contains(name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verify_fails_for_missing_tool() {
        let tools = Tools {
            ffprobe: "definitely-not-a-real-ffprobe".into(),
            ..Default::default()
        };

        match tools.verify().await {
            Err(Error::ToolUnavailable { tool, .. }) => assert_eq!(tool, "ffprobe"),
            other => panic!("expected ToolUnavailable, got: {other:?}"),
        }
    }

    /// What ffmpeg 8.1 prints for `-encoders` (abbreviated)
    const ENCODERS: &str = "\
Encoders:
 V..... = Video
 A..... = Audio
 S..... = Subtitle
 .F.... = Frame-level multithreading
 ..S... = Slice-level multithreading
 ...X.. = Codec is experimental
 ....B. = Supports draw_horiz_band
 .....D = Supports direct rendering method 1
 ------
 V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)
 V....D libx265              libx265 H.265 / HEVC (codec hevc)
 V..... libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 A....D aac                  AAC (Advanced Audio Coding)
 A....D aac_mf               AAC via MediaFoundation (codec aac)
 A....D ac3                  ATSC A/52A (AC-3)
 A....D ac3_fixed            ATSC A/52A (AC-3) (codec ac3)
 A....D eac3                 ATSC A/52 E-AC-3
 A....D flac                 FLAC (Free Lossless Audio Codec)
 A..X.D opus                 Opus
 A....D libopus              libopus Opus (codec opus)
 S..... srt                  SubRip subtitle (codec subrip)
";

    #[test]
    fn an_encoder_is_found_by_its_whole_name() {
        assert!(missing_encoders(ENCODERS).is_empty());

        // the listing without the line of the encoder `name`
        let without = |name: &str| -> String {
            let kept = ENCODERS
                .lines()
                .filter(|line| line.split_whitespace().nth(1) != Some(name));
            kept.map(|line| format!("{line}\n")).collect()
        };
        assert_eq!(
            missing_encoders(&without("libopus")),
            ["libopus"],
            "the native `opus` is another encoder"
        );
        assert_eq!(missing_encoders(&without("ac3")), ["ac3"]);
        assert_eq!(
            missing_encoders(&without("libsvtav1")),
            ["libsvtav1"],
            "a video line counts too, whatever its flags"
        );
        assert_eq!(
            missing_encoders("no listing"),
            [
                "flac",
                "libopus",
                "aac",
                "eac3",
                "ac3",
                "libx265",
                "libsvtav1"
            ]
        );
    }

    #[tokio::test]
    async fn verify_fails_for_an_ffmpeg_that_lacks_an_encoder() {
        #[cfg(windows)]
        let script = "echo  ------ & echo  A....D flac & echo  A....D aac & echo  A....D ac3 & echo  A..X.D opus";
        #[cfg(not(windows))]
        let script = "echo ' ------'; echo ' A....D flac'; echo ' A....D aac'; echo ' A....D ac3'; echo ' A..X.D opus'";

        let listing = crate::backends::script(script);
        match check_encoders(listing, Path::new("ffmpeg")).await {
            Err(e @ Error::EncodersMissing { .. }) => assert_eq!(
                e.to_string(),
                "`ffmpeg` at `ffmpeg` cannot encode with libopus, eac3, libx265, libsvtav1"
            ),
            other => panic!("expected EncodersMissing, got: {other:?}"),
        }

        // a listing that fails is a tool that cannot be used
        let failed = crate::backends::script("exit 3");
        assert!(matches!(
            check_encoders(failed, Path::new("ffmpeg")).await,
            Err(Error::ToolUnavailable { tool: "ffmpeg", .. })
        ));
    }

    #[test]
    fn a_filter_is_found_by_its_name() {
        let listing =
            " ... crop    V->V   Crop the input video.\n TSC zscale  V->V   Apply resizing.";
        assert!(missing_filters(listing).is_empty());
        let homebrew = " ... crop              V->V       Crop the input video.";
        assert_eq!(missing_filters(homebrew), ["zscale"]);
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
