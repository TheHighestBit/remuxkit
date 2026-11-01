use std::ffi::OsString;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, PoisonError};

use super::decode::{
    DecodedStream, HardwareApi, HardwareDecoder, falls_back_to_software, no_decode_reason,
    stream_decoder_args,
};
use super::{ProbeRun, run_fed_probe};
use crate::backends::ffmpeg::log::{FAILED_HARDWARE_SETUP, NO_HARDWARE_AV1_DECODE};
use crate::spec::VideoCodec;
use crate::tools::ToolProgram;

/// A clip a decoder's trial decodes, with what the CPU decodes it into
struct TrialClip {
    bytes: &'static [u8],
    /// ffmpeg's demuxer of the clip
    demuxer: &'static str,
    /// The MD5 of the clip's frames in yuv420p10le, as the CPU decodes them
    frames_md5: &'static str,
}

/// Two 10-bit frames of HEVC, 384 by 216 pixels. NVDEC takes no HEVC
/// picture under 144 pixels a side. x265 codes the 216 rows as 224, with
/// a crop, so a trial takes in the decoder's crop too. ffmpeg wrote them
/// from `-f lavfi -i testsrc2=size=384x216:rate=24,format=yuv420p10le`
/// with `-c:v libx265 -preset ultrafast -x265-params
/// info=0:keyint=2:bframes=0`
const HEVC_TRIAL_CLIP: TrialClip = TrialClip {
    bytes: include_bytes!("decode_trial.hevc"),
    demuxer: "hevc",
    frames_md5: "3d04020b8dd699dd8d938e71ed37e8a6",
};

/// Eight 10-bit frames of AV1 in IVF, 384 by 216 pixels, coded for random
/// access. A key frame comes first. Three inter frames are hidden. Frame
/// headers with `show_existing_frame` show them later. ffmpeg wrote
/// them from `-f lavfi -i testsrc2=size=384x216:rate=24,format=yuv420p10le
/// -frames:v 8` with `-c:v libsvtav1 -preset 12 -crf 50 -svtav1-params
/// mini-gop-size=8:film-grain=0`. A decoder adds film grain itself, so a
/// clip with grain could decode differently. The bundle's AV1 decode
/// through Vulkan without VK_KHR_video_maintenance2 gave other inter
/// frames than the CPU's on an RTX 3090 (driver 621.01). A key frame and
/// one inter frame decoded right there
const AV1_TRIAL_CLIP: TrialClip = TrialClip {
    bytes: include_bytes!("decode_trial.ivf"),
    demuxer: "ivf",
    frames_md5: "0d18ed49e8b382f0618aaa2b88c9ce86",
};

/// Why a decoder whose trial gave other frames than the CPU's does not
/// decode the trial's codec here. It follows the codec's name
const WRONG_FRAMES: &str = "decodes 10-bit frames other than the CPU's";

/// Why a decoder whose trial crashed ffmpeg does not decode the trial's
/// codec here. It follows the codec's name
const CRASHED: &str = "crashes ffmpeg";

/// The verdicts of the decode trials this process ran. A trial that could
/// not tell is left out, and runs again
static KEPT_VERDICTS: Mutex<Vec<KeptVerdict>> = Mutex::new(Vec::new());

/// The verdict of one trial, with what ran it
#[derive(Debug)]
struct KeptVerdict {
    ffmpeg: ToolProgram,
    decoder: HardwareDecoder,
    /// The codec of the trial's clip
    codec: VideoCodec,
    verdict: TrialVerdict,
}

/// What a decoder's trial of a codec found
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrialVerdict {
    /// The decoder gave the CPU's frames
    Right,
    /// The decoder gave other frames, or dropped some
    WrongFrames,
    /// The decoder decoded nothing. ffmpeg's own AV1 decoder found no
    /// hardware decode of the clip, and has no software to go on in
    NoDecode,
    /// ffmpeg crashed. A job's decode would crash it too
    Crashed,
}

impl TrialVerdict {
    /// Why a decoder of `api` with this verdict does not decode the trial's
    /// codec here. `None` for the CPU's frames
    fn refusal(self, api: HardwareApi) -> Option<String> {
        match self {
            TrialVerdict::Right => None,
            TrialVerdict::WrongFrames => Some(WRONG_FRAMES.to_owned()),
            TrialVerdict::NoDecode => Some(no_decode_reason(api)),
            TrialVerdict::Crashed => Some(CRASHED.to_owned()),
        }
    }
}

/// Why `decoder` does not decode `codec` here, by its trial on the clip of
/// `codec`. A decoder that decodes the clip into other frames than the
/// CPU's is refused. On Intel's Windows driver 32.0.101.8826, ffmpeg's
/// Vulkan copied frames out of the GPU as zeros, and logged nothing.
/// Frames a decoder drops count as wrong. A decoder whose trial of AV1
/// decodes nothing is refused too. So is a decoder whose trial crashes
/// ffmpeg. Intel's Vulkan decode of AV1 crashed it on driver
/// 32.0.101.8826, with an access violation. `None` when the trial cannot
/// tell, and a job's decode then shows whether the decoder works. The
/// verdict of a trial that could tell is kept for the rest of the process,
/// by decoder and codec
pub(super) fn trial_refusal(
    ffmpeg: &ToolProgram,
    decoder: &HardwareDecoder,
    codec: VideoCodec,
    cancel: &AtomicBool,
) -> Option<String> {
    let verdicts = || KEPT_VERDICTS.lock().unwrap_or_else(PoisonError::into_inner);
    let kept = (verdicts().iter())
        .find(|kept| kept.ffmpeg == *ffmpeg && kept.decoder == *decoder && kept.codec == codec)
        .map(|kept| kept.verdict);
    let verdict = match kept {
        Some(verdict) => verdict,
        None => {
            let args = decode_trial_args(Some(decoder), codec);
            let clip = trial_clip(codec).bytes;
            let run = run_fed_probe(ffmpeg, &args, Some(clip), cancel);
            // a trial that cannot tell refuses nothing
            let verdict = run.and_then(|run| verdict_of_run(&run, codec))?;
            verdicts().push(KeptVerdict {
                ffmpeg: ffmpeg.clone(),
                decoder: decoder.clone(),
                codec,
                verdict,
            });
            verdict
        }
    };

    verdict.refusal(decoder.api())
}

/// The trial's clip of `codec`
fn trial_clip(codec: VideoCodec) -> &'static TrialClip {
    match codec {
        VideoCodec::Hevc => &HEVC_TRIAL_CLIP,
        VideoCodec::Av1 => &AV1_TRIAL_CLIP,
    }
}

/// The arguments of a run that decodes the clip of `codec` from stdin with
/// `hardware`, or on the CPU without it, and logs the MD5 of its frames
fn decode_trial_args(hardware: Option<&HardwareDecoder>, codec: VideoCodec) -> Vec<OsString> {
    let demuxer = trial_clip(codec).demuxer;
    let input = ["-f", demuxer, "-i", "pipe:0"].map(OsString::from);

    frames_md5_args(hardware, codec, &input)
}

/// The arguments of a run that decodes the first stream of an input with
/// `hardware`, or on the CPU without it, and logs the MD5 of its frames.
/// The stream is a video stream of `codec`. `input` are the arguments that
/// open the input
pub(super) fn frames_md5_args(
    hardware: Option<&HardwareDecoder>,
    codec: VideoCodec,
    input: &[OsString],
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "level+error"].map(OsString::from).into();
    args.extend(stream_decoder_args(
        hardware,
        &[DecodedStream { index: 0, codec }],
    ));
    args.extend_from_slice(input);
    let frames = [
        "-map",
        "0:v:0",
        "-c:v",
        "rawvideo",
        "-pix_fmt",
        "yuv420p10le",
    ];
    let hash = ["-f", "md5", "pipe:2"];
    args.extend(frames.into_iter().chain(hash).map(OsString::from));

    args
}

/// The MD5 that the MD5 muxer logs, in `log`. The muxer logs `MD5=` and
/// the hash, also of no frames. `None` when the log holds none
pub(super) fn frames_md5_in_log(log: &str) -> Option<&str> {
    (log.lines()).find_map(|line| line.trim().strip_prefix("MD5="))
}

/// The verdict of the trial of `codec` that ran as `run`. A crash refuses
/// the decoder, also after the log's MD5. A job's ffmpeg would crash as
/// it ended. `None` when the run cannot tell (`verdict_in_log`)
fn verdict_of_run(run: &ProbeRun, codec: VideoCodec) -> Option<TrialVerdict> {
    match run.crashed {
        true => Some(TrialVerdict::Crashed),
        false => verdict_in_log(&run.log, codec),
    }
}

/// The verdict of the trial of `codec` whose log is `log`. ffmpeg's own
/// AV1 decoder decodes nothing when the API fails to set up. It also
/// decodes nothing when the API has no decode of the clip. `None` when the
/// log cannot tell. A log without an MD5 cannot tell, as when ffmpeg fails
/// to open the device or is stopped. Nor can a log whose HEVC decoder
/// failed to set up, since the CPU then decoded the clip
fn verdict_in_log(log: &str, codec: VideoCodec) -> Option<TrialVerdict> {
    let set_up_failed = log.contains(FAILED_HARDWARE_SETUP);
    let decoded_nothing = set_up_failed || log.contains(NO_HARDWARE_AV1_DECODE);
    if !falls_back_to_software(codec) && decoded_nothing {
        return Some(TrialVerdict::NoDecode);
    }
    if set_up_failed {
        return None;
    }
    let md5 = frames_md5_in_log(log)?;

    Some(match md5 == trial_clip(codec).frames_md5 {
        true => TrialVerdict::Right,
        false => TrialVerdict::WrongFrames,
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::gpu;
    use super::*;
    use crate::backends::ffmpeg::encode_args::tests::strs;

    #[test]
    fn the_trial_clips_frames_decoded_on_the_cpu_have_the_kept_md5() {
        let not_cancelled = AtomicBool::new(false);
        let ffmpeg = crate::testing::ffmpeg();
        for codec in VideoCodec::ALL {
            let args = decode_trial_args(None, codec);
            let clip = trial_clip(codec).bytes;
            let run = run_fed_probe(&ffmpeg, &args, Some(clip), &not_cancelled);
            let run = run.expect("the trial runs");

            assert!(run.succeeded, "{codec}: {}", run.log);
            let verdict = verdict_in_log(&run.log, codec);
            assert_eq!(verdict, Some(TrialVerdict::Right), "{codec}: {}", run.log);
        }
    }

    #[test]
    fn a_trial_gives_wrong_frames_when_it_logs_another_md5() {
        let hevc = |log: &str| verdict_in_log(log, VideoCodec::Hevc);
        // Intel's Vulkan on driver 32.0.101.8826
        let zeros = "MD5=ea8743052a822e688016b669900b6eca\n";
        assert_eq!(hevc(zeros), Some(TrialVerdict::WrongFrames));
        let right = format!("MD5={}\r\n", HEVC_TRIAL_CLIP.frames_md5);
        assert_eq!(hevc(&right), Some(TrialVerdict::Right));
        // each codec's clip has its own frames
        let av1 = |log: &str| verdict_in_log(log, VideoCodec::Av1);
        assert_eq!(av1(&right), Some(TrialVerdict::WrongFrames));

        // a trial whose device did not open, or that ended early, logs no
        // MD5 and cannot tell
        let failed = "[hevc @ 000001] [error] Hardware device setup failed for decoder\n";
        assert_eq!(hevc(failed), None);
        assert_eq!(hevc(""), None);
        assert_eq!(av1(""), None);
        // nor can a trial that the CPU decoded in the decoder's place
        let fell_back = format!(
            "[hevc @ 000001] [error] Failed setup for format vulkan: hwaccel initialisation \
             returned error.\n{right}"
        );
        assert_eq!(hevc(&fell_back), None);
    }

    #[test]
    fn a_trial_of_av1_that_decodes_nothing_refuses_the_decoder() {
        let av1 = |log: &str| verdict_in_log(log, VideoCodec::Av1);
        // ffmpeg's own AV1 decoder has no software to go on in. Direct3D 11
        // of a 4:4:4 stream logs this
        let unsupported = "\
[av1 @ 000001] [error] Your platform doesn't support hardware accelerated AV1 decoding.
[av1 @ 000001] [error] Failed to get pixel format.
MD5=d41d8cd98f00b204e9800998ecf8427e
";
        assert_eq!(av1(unsupported), Some(TrialVerdict::NoDecode));
        let failed_setup = "\
[av1 @ 000001] [error] Failed setup for format vulkan: hwaccel initialisation returned error.
";
        assert_eq!(av1(failed_setup), Some(TrialVerdict::NoDecode));
        // frames a decoder drops are wrong frames
        let dropped = "MD5=d41d8cd98f00b204e9800998ecf8427e\n";
        assert_eq!(av1(dropped), Some(TrialVerdict::WrongFrames));
        let right = format!("MD5={}\n", AV1_TRIAL_CLIP.frames_md5);
        assert_eq!(av1(&right), Some(TrialVerdict::Right));

        // only the CPU's frames give no reason to refuse the decoder
        let refusal = |verdict: TrialVerdict| verdict.refusal(HardwareApi::Vulkan);
        assert!(refusal(TrialVerdict::NoDecode).is_some());
        assert!(refusal(TrialVerdict::WrongFrames).is_some());
        assert_eq!(refusal(TrialVerdict::Right), None);
    }

    #[test]
    fn a_trial_that_crashes_ffmpeg_refuses_the_decoder() {
        let av1 = |crashed: bool, log: &str| {
            let run = ProbeRun {
                succeeded: false,
                crashed,
                log: log.to_owned(),
            };
            verdict_of_run(&run, VideoCodec::Av1)
        };
        // Intel's Vulkan on driver 32.0.101.8826 crashed before any frame
        assert_eq!(av1(true, ""), Some(TrialVerdict::Crashed));
        // a crash after the frames crashes a job's ffmpeg as it ends
        let right = format!("MD5={}\n", AV1_TRIAL_CLIP.frames_md5);
        assert_eq!(av1(true, &right), Some(TrialVerdict::Crashed));
        // a failure without a crash and without an MD5 cannot tell
        assert_eq!(av1(false, ""), None);

        let refusal = TrialVerdict::Crashed.refusal(HardwareApi::Vulkan);
        assert!(refusal.is_some());
    }

    #[test]
    fn a_trials_verdict_is_kept_for_its_decoder_and_its_codec() {
        // an ffmpeg of this test's own, so no other test keeps a verdict of
        // it
        let ffmpeg = ToolProgram::External("kept-verdicts-ffmpeg".into());
        let decoder = HardwareDecoder::platform(HardwareApi::D3d11va);
        let kept = KeptVerdict {
            ffmpeg: ffmpeg.clone(),
            decoder: decoder.clone(),
            codec: VideoCodec::Av1,
            verdict: TrialVerdict::NoDecode,
        };
        KEPT_VERDICTS.lock().unwrap().push(kept);
        let not_cancelled = AtomicBool::new(false);
        let refusal = |codec| trial_refusal(&ffmpeg, &decoder, codec, &not_cancelled);

        // the kept verdict refuses AV1 without a run
        assert_eq!(
            refusal(VideoCodec::Av1),
            TrialVerdict::NoDecode.refusal(decoder.api())
        );
        // HEVC's trial runs, cannot start, and cannot tell
        assert_eq!(refusal(VideoCodec::Hevc), None);
    }

    #[test]
    fn a_trial_decodes_the_clip_from_stdin_and_logs_its_md5() {
        let gpus = [gpu(1, "Intel(R) Graphics", false, 0x7d41)];
        let decoder = HardwareDecoder::vulkan(&gpus[0], &gpus);
        let args = |codec| strs(&decode_trial_args(Some(&decoder), codec)).join(" ");
        assert_eq!(
            args(VideoCodec::Hevc),
            "-v level+error -hwaccel vulkan -hwaccel_device 1 -f hevc -i pipe:0 -map 0:v:0 \
             -c:v rawvideo -pix_fmt yuv420p10le -f md5 pipe:2"
        );
        assert_eq!(
            args(VideoCodec::Av1),
            "-v level+error -hwaccel vulkan -hwaccel_device 1 -c:0 av1 -f ivf -i pipe:0 \
             -map 0:v:0 -c:v rawvideo -pix_fmt yuv420p10le -f md5 pipe:2"
        );

        assert_eq!(
            frames_md5_in_log("[info] x\nMD5=0123abcd\r\n"),
            Some("0123abcd")
        );
        assert_eq!(frames_md5_in_log("[error] no frame\n"), None);
    }
}
