use std::f32::consts::{PI, TAU};
use std::ffi::OsStr;
use std::fs;

use rayon::prelude::*;

use super::encode_args::muxer;
use super::encode_args::tests::{encoded, encoding, source};
use super::*;
use crate::dovi::{self, IvfReader, METADATA_TYPE_HDR_CLL, METADATA_TYPE_HDR_MDCV};
use crate::probe::{Hdr10Info, VideoTrack};
use crate::spec::{AudioCodec, Rates, Takes, VideoCodec, VideoEncode, VideoEncoder};
use crate::static_hdr10::tests::P3_1000_HDR10;
use crate::testing::{
    self, PQ_COLOUR, hevc_source, nvenc_encode, pq_source, probed, run_encode, run_mkvmerge,
};
use crate::tools::ToolProgram;

const RATE: usize = 48_000;

/// The samples of one slot of a tone source. Each channel sounds in a
/// slot of its own
const SLOT: usize = RATE / 2;

/// The length of a noise source at 48 kHz
const NOISE_SECS: usize = 10;

/// ffmpeg's layouts of up to eight channels, each with its channels
const LAYOUTS: [(&str, usize); 30] = [
    ("mono", 1),
    ("stereo", 2),
    ("2.1", 3),
    ("3.0", 3),
    ("3.0(back)", 3),
    ("4.0", 4),
    ("quad", 4),
    ("quad(side)", 4),
    ("3.1", 4),
    ("5.0", 5),
    ("5.0(side)", 5),
    ("4.1", 5),
    ("5.1", 6),
    ("5.1(side)", 6),
    ("6.0", 6),
    ("6.0(front)", 6),
    ("3.1.2", 6),
    ("hexagonal", 6),
    ("6.1", 7),
    ("6.1(back)", 7),
    ("6.1(front)", 7),
    ("7.0", 7),
    ("7.0(front)", 7),
    ("7.1", 8),
    ("7.1(wide)", 8),
    ("7.1(wide-side)", 8),
    ("5.1.2", 8),
    ("5.1.2(back)", 8),
    ("octagonal", 8),
    ("cube", 8),
];

/// The stdout of `tool` run with `args`, or its stderr when it fails
fn output<S: AsRef<OsStr>>(tool: &ToolProgram, args: &[S]) -> Result<Vec<u8>, String> {
    let output = tool.blocking_command().args(args).output().unwrap();
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

/// The lines `tool` prints when run with `args`
fn lines(tool: &ToolProgram, args: &[&str]) -> Vec<String> {
    let printed = output(tool, args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
    let printed = String::from_utf8(printed).unwrap();
    printed.lines().map(str::to_owned).collect()
}

fn utf8(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Writes the 16-bit PCM in `pcm` as a FLAC track in Matroska, read as
/// `layout` at `sample_rate` Hz. FLAC keeps the name of any layout
fn flac_source(ffmpeg: &ToolProgram, pcm: &Path, sample_rate: u32, layout: &str, to: &Path) {
    let sample_rate = sample_rate.to_string();
    let mut args = vec!["-v", "error", "-y", "-f", "s16le", "-ar", &sample_rate];
    args.extend(["-ch_layout", layout, "-i", utf8(pcm), "-c:a", "flac"]);
    args.extend(["-f", "matroska", utf8(to)]);
    output(ffmpeg, &args).unwrap_or_else(|e| panic!("{layout}: {e}"));
}

/// 16-bit PCM of `channels` channels. Channel `n` carries a 100 Hz
/// tone over the middle of slot `n`, and silence in every other slot
fn tones(channels: usize) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(channels * SLOT * channels * 2);
    for n in 0..channels * SLOT {
        let at = (n % SLOT) as f32 / SLOT as f32;
        let level = if (0.2..0.8).contains(&at) {
            let fade = (PI * (at - 0.2) / 0.6).sin();
            0.5 * fade * (TAU * 100.0 * n as f32 / RATE as f32).sin()
        } else {
            0.0
        };
        for channel in 0..channels {
            let sample = if channel == n / SLOT { level } else { 0.0 };
            pcm.extend(((sample * 32767.0) as i16).to_le_bytes());
        }
    }

    pcm
}

/// 16-bit PCM of white noise in `channels` channels, a quarter of
/// full scale
fn noise(channels: usize) -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let samples = (0..channels * RATE * NOISE_SECS).map(|_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 48) as u16 as i16 / 4
    });

    samples.flat_map(i16::to_le_bytes).collect()
}

/// The samples of 32-bit float PCM
fn samples(pcm: &[u8]) -> Vec<f32> {
    let (samples, _) = pcm.as_chunks::<4>();
    samples.iter().map(|b| f32::from_le_bytes(*b)).collect()
}

/// How loud each of the `channels` of `pcm` is over the middle fifth
/// of `slot`
fn levels(pcm: &[f32], channels: usize, slot: usize) -> Vec<f32> {
    let start = slot * SLOT + SLOT * 2 / 5;
    let mut squares = vec![0.0; channels];
    for frame in pcm.chunks_exact(channels).skip(start).take(SLOT / 5) {
        for (sum, sample) in squares.iter_mut().zip(frame) {
            *sum += sample * sample;
        }
    }

    squares
        .into_iter()
        .map(|sum: f32| (sum / (SLOT / 5) as f32).sqrt())
        .collect()
}

/// A rate `codec` writes `channels` at, well inside both ends: the
/// middle of a table, and four times the low end of a range
fn inner_rate(codec: AudioCodec, channels: usize) -> Option<u32> {
    match codec.rates(channels as u32, RATE as u32)? {
        Rates::Table(rates) => Some(rates[rates.len() / 2]),
        Rates::Range(range) => Some(range.start() * 4),
    }
}

/// Every layout a codec takes is encoded from a tone source, into Matroska
/// and into the codec's own format. Each tone comes back in the channel it
/// went in by, and the layout comes back named
#[test]
fn keeps_the_channels_of_every_layout_a_codec_takes() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let dir = tempfile::tempdir().unwrap();
    for channels in 1..=8 {
        fs::write(dir.path().join(format!("{channels}.pcm")), tones(channels)).unwrap();
    }
    let source_of = |case: usize| dir.path().join(format!("{case}.mka"));
    std::thread::scope(|scope| {
        for (case, (layout, channels)) in LAYOUTS.into_iter().enumerate() {
            let (ffmpeg, to) = (&ffmpeg, source_of(case));
            let pcm = dir.path().join(format!("{channels}.pcm"));
            scope.spawn(move || flac_source(ffmpeg, &pcm, RATE as u32, layout, &to));
        }
    });

    let check = |codec: AudioCodec, case: usize| {
        let (layout, channels) = LAYOUTS[case];
        let relabel = match codec.takes(layout) {
            Takes::Direct => None,
            Takes::Relabel(to) => Some(to),
            Takes::Refused => return,
        };
        let probed = source("flac", channels as u32, layout, RATE as u32);
        let track = encoded(0, encoding(codec, inner_rate(codec, channels)), &probed);
        let at = |extension: &str| {
            let name = format!("{}-{case}.{extension}", codec.encoder());
            dir.path().join(name)
        };
        let (scratch, extracted) = (at("mka"), at(muxer(&track)));
        let outputs = [
            EncodeOutput::Scratch {
                path: &scratch,
                offset_micros: 0,
                tracks: vec![track],
            },
            EncodeOutput::Extraction {
                path: &extracted,
                track,
            },
        ];
        run_encode(&ffmpeg, &source_of(case), &outputs)
            .unwrap_or_else(|e| panic!("{layout} to {codec}: {e}"));

        // the AC-3 decoder names a pair of back surrounds as side ones
        let written = match (codec, relabel.unwrap_or(layout)) {
            (AudioCodec::Eac3 | AudioCodec::Ac3, back @ ("quad" | "5.0" | "5.1")) => {
                format!("{back}(side)")
            }
            (_, layout) => layout.to_owned(),
        };
        for file in [&scratch, &extracted] {
            let name = format!("{layout} to {codec} in {}", file.display());
            let mut args = vec!["-v", "error", "-select_streams", "a:0", "-show_entries"];
            args.extend(["stream=channels,channel_layout", "-of", "default=nw=1:nk=1"]);
            args.push(utf8(file));
            let probed = lines(&ffprobe, &args);
            assert_eq!(probed, [channels.to_string(), written.clone()], "{name}");

            let args = ["-v", "error", "-i", utf8(file), "-f", "f32le", "-"];
            let pcm = output(&ffmpeg, &args).unwrap_or_else(|e| panic!("{name}: {e}"));
            let pcm = samples(&pcm);
            for slot in 0..channels {
                let levels = levels(&pcm, channels, slot);
                let quiet = |channel: usize| levels[channel] < levels[slot] / 10.0;
                assert!(
                    levels[slot] > 0.2 && (0..channels).all(|c| c == slot || quiet(c)),
                    "{name}: the tone of channel {slot} came back as {levels:?}"
                );
            }
        }
    };

    // rayon runs a check per core. A thread for each of the 150 checks
    // would start more ffmpegs than macOS lets a process open files for
    let cases: Vec<(AudioCodec, usize)> = (AudioCodec::ALL.into_iter())
        .flat_map(|codec| (0..LAYOUTS.len()).map(move |case| (codec, case)))
        .collect();
    cases
        .into_par_iter()
        .for_each(|(codec, case)| check(codec, case));
}

/// White noise of one, two and the most channels is encoded at each end of
/// the rates. The encoder writes at the rate it was asked for. Past the
/// ends it does not. E-AC-3 is also encoded at each sample rate it is
/// written at, and from two it resamples
#[test]
fn writes_at_each_end_of_the_rates() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let dir = tempfile::tempdir().unwrap();
    let layouts = [(1, "mono"), (2, "stereo"), (6, "5.1"), (8, "7.1")];
    let layout_of = |channels: usize| layouts.iter().find(|(n, _)| *n == channels).unwrap().1;
    let resampled = [44_100, 32_000, 96_000, 22_050];
    let source_of = |channels: usize, sample_rate: u32| {
        let name = format!("{channels}-{sample_rate}.mka");
        dir.path().join(name)
    };
    // the noise of each channel count at 48 kHz, and the stereo one
    // read at each other rate
    let sources = (layouts.iter().map(|(channels, _)| (*channels, RATE as u32)))
        .chain(resampled.iter().map(|rate| (2, *rate)));
    for (channels, _) in layouts {
        fs::write(dir.path().join(format!("{channels}.pcm")), noise(channels)).unwrap();
    }
    std::thread::scope(|scope| {
        for (channels, sample_rate) in sources {
            let (ffmpeg, to) = (&ffmpeg, source_of(channels, sample_rate));
            let pcm = dir.path().join(format!("{channels}.pcm"));
            let layout = layout_of(channels);
            scope.spawn(move || flac_source(ffmpeg, &pcm, sample_rate, layout, &to));
        }
    });

    // the kbps `codec` writes when asked for `kbps`, or ffmpeg's refusal
    let written = |codec: AudioCodec, channels: usize, sample_rate: u32, kbps: u32| {
        let probed = source("flac", channels as u32, layout_of(channels), sample_rate);
        let track = encoded(0, encoding(codec, Some(kbps)), &probed);
        let name = format!("{}-{channels}-{sample_rate}.mka", codec.encoder());
        let scratch = dir.path().join(name);
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![track],
        }];
        run_encode(&ffmpeg, &source_of(channels, sample_rate), &outputs)?;

        let mut args = vec!["-v", "error", "-select_streams", "a:0", "-show_entries"];
        args.extend(["packet=size", "-of", "default=nw=1:nk=1", utf8(&scratch)]);
        let sizes = lines(&ffprobe, &args);
        let bytes: u64 = sizes.iter().map(|size| size.parse::<u64>().unwrap()).sum();
        let secs = (NOISE_SECS * RATE) as f64 / f64::from(sample_rate);

        Ok::<f64, String>(bytes as f64 * 8.0 / secs / 1000.0)
    };

    let check = |codec: AudioCodec, channels: usize, sample_rate: u32| {
        let name = format!("{codec} of {channels} channels at {sample_rate} Hz");
        let (low, high) = match codec.rates(channels as u32, sample_rate).unwrap() {
            Rates::Table(rates) => (rates[0], rates[rates.len() - 1]),
            Rates::Range(range) => (*range.start(), *range.end()),
        };
        // the share of `kbps` that is written when it is asked for
        let share = |kbps: u32| {
            let wrote = written(codec, channels, sample_rate, kbps);
            wrote.unwrap_or_else(|e| panic!("{name}, {kbps} kbps: {e}")) / f64::from(kbps)
        };

        // Opus aims at its rate and lands under it
        let close = match codec {
            AudioCodec::Opus => 0.5..1.1,
            AudioCodec::Aac => 0.97..1.03,
            _ => 0.99..1.01,
        };
        for kbps in [low, high] {
            let share = share(kbps);
            assert!(close.contains(&share), "{name}, {kbps} kbps: {share}");
        }

        match codec {
            // a rate off the table is moved to the nearest one on it
            AudioCodec::Ac3 => {
                let moved = share(600) * 600.0 / 576.0;
                assert!(close.contains(&moved), "{name}, 600 kbps: {moved}");
            }
            AudioCodec::Opus | AudioCodec::Eac3 => {
                let refused = written(codec, channels, sample_rate, high + 1);
                assert!(refused.is_err(), "{name} past {high} kbps: {refused:?}");
            }
            AudioCodec::Aac => {
                let (under, over) = (share(low / 2), share(high * 3 / 2));
                assert!(under > 1.1 && over < 0.95, "{name}: {under} and {over}");
            }
            AudioCodec::Flac => unreachable!(),
        }
    };

    std::thread::scope(|scope| {
        let check = &check;
        for codec in AudioCodec::ALL.into_iter().filter(|c| !c.is_lossless()) {
            for channels in [1, 2, codec.max_channels() as usize] {
                scope.spawn(move || check(codec, channels, RATE as u32));
            }
        }
        for sample_rate in resampled {
            scope.spawn(move || check(AudioCodec::Eac3, 2, sample_rate));
        }
    });
}

/// Runs with mkvmerge in tools/. A track with a click one second in is
/// encoded and muxed back beside its source's video. The click plays when
/// it did in the source. That holds for audio that starts with the video,
/// for audio that starts half a second late, and for a file whose every
/// track starts late
#[test]
fn keeps_a_click_in_time_whatever_the_start() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let Some(mkvmerge) = testing::dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (video, audio) = (dir.path().join("video.hevc"), dir.path().join("click.flac"));
    let picture = "testsrc=size=320x240:rate=24000/1001:duration=4";
    let mut args = vec!["-v", "error", "-f", "lavfi", "-i", picture];
    args.extend(["-c:v", "libx265", "-preset", "ultrafast"]);
    args.extend(["-x265-params", "log-level=error"]);
    args.extend(["-f", "hevc", utf8(&video)]);
    output(&ffmpeg, &args).unwrap();
    let click = "aevalsrc='if(eq(n,48000),0.9,0)|if(eq(n,48000),0.9,0)':s=48000:d=4";
    let mut args = vec!["-v", "error", "-f", "lavfi", "-i", click];
    args.extend(["-c:a", "flac", utf8(&audio)]);
    output(&ffmpeg, &args).unwrap();

    // mkvmerge exits with 1 when it only warns
    let mux = |args: &[&str]| {
        let output = std::process::Command::new(&mkvmerge)
            .args(args)
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(matches!(output.status.code(), Some(0 | 1)), "{printed}");
    };
    // when the loudest sample of the audio of `file` plays, in seconds
    let click = |file: &Path| {
        let mut args = vec!["-v", "error", "-copyts", "-i", utf8(file), "-map", "0:a:0"];
        args.extend(["-af", "aresample=async=1:first_pts=0", "-ac", "1"]);
        args.extend(["-f", "f32le", "-"]);
        let pcm = samples(&output(&ffmpeg, &args).unwrap());
        let loudest = (0..pcm.len()).max_by(|a, b| pcm[*a].abs().total_cmp(&pcm[*b].abs()));
        loudest.unwrap() as f64 / RATE as f64
    };

    let check = |name: &str, video_late: bool, audio_late: bool| {
        let at = |file: &str| dir.path().join(format!("{name}.{file}"));
        let (source_file, scratch, muxed) = (at("source.mkv"), at("scratch.mka"), at("muxed.mkv"));
        let mut args = vec!["-q", "-o", utf8(&source_file)];
        if video_late {
            args.extend(["--sync", "0:500"]);
        }
        args.extend(["--default-duration", "0:24000/1001p", utf8(&video)]);
        if audio_late {
            args.extend(["--sync", "0:500"]);
        }
        args.push(utf8(&audio));
        mux(&args);

        let expected = if audio_late { 1.5 } else { 1.0 };
        assert!((click(&source_file) - expected).abs() < 0.0005, "{name}");
        let mut args = vec!["-v", "error", "-show_entries", "format=start_time"];
        args.extend(["-of", "default=nw=1:nk=1", utf8(&source_file)]);
        let start_secs: f64 = lines(&ffprobe, &args)[0].parse().unwrap();
        assert_eq!(start_secs, if video_late { 0.5 } else { 0.0 }, "{name}");

        let probed = source("flac", 2, "stereo", RATE as u32);
        for codec in AudioCodec::ALL {
            let track = encoded(1, encoding(codec, inner_rate(codec, 2)), &probed);
            let outputs = [EncodeOutput::Scratch {
                path: &scratch,
                offset_micros: if video_late { 500_000 } else { 0 },
                tracks: vec![track],
            }];
            run_encode(&ffmpeg, &source_file, &outputs)
                .unwrap_or_else(|e| panic!("{name} {codec}: {e}"));

            mux(&[
                "-q",
                "-o",
                utf8(&muxed),
                "-A",
                utf8(&source_file),
                utf8(&scratch),
            ]);
            let moved = click(&muxed) - expected;
            assert!(moved.abs() < 0.0015, "{name} {codec}: moved by {moved} s");
        }
    };

    std::thread::scope(|scope| {
        let check = &check;
        scope.spawn(move || check("together", false, false));
        scope.spawn(move || check("audio-late", false, true));
        scope.spawn(move || check("all-late", true, true));
    });
}

/// An AC-3 stream that turns from stereo to 5.1 is encoded, then one with
/// damaged frames. The log names the stream that changed, and counts the
/// errors ffmpeg concealed
#[test]
fn logs_a_change_of_layout_and_the_errors_it_conceals() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    let tone = "sine=frequency=300:duration=2:sample_rate=48000";
    let ac3 = |layout: &str, to: &Path| {
        let mut args = vec!["-v", "error", "-f", "lavfi", "-i", tone];
        args.extend(["-ch_layout", layout, "-c:a", "ac3", "-f", "ac3", utf8(to)]);
        output(&ffmpeg, &args).unwrap();
        fs::read(to).unwrap()
    };
    let (stereo, surround) = (ac3("stereo", &at("a.ac3")), ac3("5.1(side)", &at("b.ac3")));
    fs::write(at("turning.ac3"), [&stereo[..], &surround[..]].concat()).unwrap();
    let mut damaged = surround;
    for frame in damaged.chunks_mut(9000).skip(1) {
        frame[..64].fill(0);
    }
    fs::write(at("damaged.ac3"), damaged).unwrap();

    // the log of `input` encoded to FLAC, once ffmpeg exits with 0
    let log_of = |input: &str, layout: &str, channels: u32| {
        let probed = source("ac3", channels, layout, RATE as u32);
        let scratch = at("scratch.mka");
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![encoded(0, encoding(AudioCodec::Flac, None), &probed)],
        }];
        let run = ffmpeg
            .blocking_command()
            .args(GLOBAL)
            .args(encode_args(&EncodeInput::File(&at(input)), &outputs))
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{input}: {printed}");

        let mut log = Log::default();
        printed.lines().for_each(|line| log.read(line));
        log
    };

    let turning = log_of("turning.ac3", "stereo", 2);
    let changed = ("0:0".to_owned(), "48000 Hz, 5.1(side)".to_owned());
    assert_eq!((turning.changes, turning.error_count), (vec![changed], 0));
    let damaged = log_of("damaged.ac3", "5.1(side)", 6);
    assert!(damaged.error_count > 0 && damaged.changes.is_empty());
}

/// The lavfi source of a moving test picture of 128 by 72 pixels in
/// `pix_fmt`
fn test_picture(pix_fmt: &str) -> String {
    format!("testsrc2=size=128x72:rate=24,format={pix_fmt}")
}

/// Each video encoder opens at each of its presets. It refuses a preset it
/// does not have
#[test]
fn opens_a_video_encoder_at_each_of_its_presets() {
    let ffmpeg = testing::ffmpeg();
    let picture = test_picture("yuv420p");
    let open = |codec: VideoCodec, preset: &str| {
        let mut args = vec!["-v", "error", "-f", "lavfi", "-i", &picture];
        args.extend(["-frames:v", "2", "-c:v", cpu_encoder(codec)]);
        args.extend(["-preset", preset, "-f", "null", "-"]);
        output(&ffmpeg, &args)
    };

    std::thread::scope(|scope| {
        let open = &open;
        for codec in VideoCodec::ALL {
            for preset in VideoEncoder::Cpu.presets(codec) {
                scope.spawn(move || {
                    let opened = open(codec, &preset.to_string());
                    opened.unwrap_or_else(|e| panic!("{codec} at {preset}: {e}"));
                });
            }
        }
    });

    assert!(open(VideoCodec::Hevc, "snail").is_err());
    assert!(open(VideoCodec::Av1, "14").is_err());
}

/// Each video encoder opens at each end of its CRFs and at none above them.
/// ffmpeg passes SVT-AV1 no CRF when asked for 0. SVT-AV1 then encodes at
/// its default CRF
#[test]
fn opens_a_video_encoder_at_each_end_of_its_crfs() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let picture = test_picture("yuv420p");
    // the bytes `codec` writes at `crf`, or ffmpeg's refusal. `None`
    // leaves the CRF to the encoder
    let encode = |codec: VideoCodec, crf: Option<u8>| {
        let crf = crf.map(|crf| crf.to_string());
        let name = format!("{codec}-{}", crf.as_deref().unwrap_or("none"));
        let to = dir.path().join(name);
        let fastest = VideoEncoder::Cpu.presets(codec)[0].to_string();
        let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", &picture];
        args.extend(["-frames:v", "5", "-c:v", cpu_encoder(codec)]);
        args.extend(["-preset", &fastest]);
        if let Some(crf) = &crf {
            args.extend(["-crf", crf]);
        }
        let muxer = match codec {
            VideoCodec::Hevc => "hevc",
            VideoCodec::Av1 => "ivf",
        };
        args.extend(["-f", muxer, utf8(&to)]);

        output(&ffmpeg, &args).map(|_| fs::read(&to).unwrap())
    };

    for codec in VideoCodec::ALL {
        let (lowest, highest) = VideoEncoder::Cpu.quality_scale(codec).range.into_inner();
        for crf in [lowest, highest] {
            let encoded = encode(codec, Some(crf));
            encoded.unwrap_or_else(|e| panic!("{codec} at CRF {crf}: {e}"));
        }
        assert!(encode(codec, Some(highest + 1)).is_err(), "{codec}");
    }

    let av1 = |crf| encode(VideoCodec::Av1, crf).unwrap();
    let without_crf = av1(None);
    assert!(av1(Some(0)) == without_crf, "a CRF of 0 is no CRF");
    assert!(av1(Some(1)) != without_crf);
}

/// Each video encoder writes a picture it takes with the layout, the depth
/// and the range it came in. It converts a YUV picture it does not take
#[test]
fn keeps_every_picture_a_video_encoder_takes() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let dir = tempfile::tempdir().unwrap();
    let formats = [
        "yuv420p",
        "yuv422p",
        "yuv444p",
        "yuvj420p",
        "yuvj422p",
        "yuvj444p",
        "yuv420p10le",
        "yuv422p10le",
        "yuv444p10le",
        "yuv420p12le",
        "yuv422p12le",
        "yuv444p12le",
    ];
    let check = |codec: VideoCodec, format: &str| {
        let name = format!("{format} to {codec}");
        let to = dir.path().join(format!("{codec}-{format}.mkv"));
        let picture = test_picture(format);
        let fastest = VideoEncoder::Cpu.presets(codec)[0].to_string();
        let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", &picture];
        args.extend(["-frames:v", "2", "-c:v", cpu_encoder(codec)]);
        args.extend(["-preset", &fastest, "-f", "matroska", utf8(&to)]);
        output(&ffmpeg, &args).unwrap_or_else(|e| panic!("{name}: {e}"));

        let mut args = vec!["-v", "error", "-select_streams", "v:0", "-show_entries"];
        args.extend(["stream=pix_fmt,color_range", "-of", "default=nw=1:nk=1"]);
        args.push(utf8(&to));
        let probed = lines(&ffprobe, &args);
        let (written, range) = (probed[0].as_str(), probed[1].as_str());

        // some decoders name a full-range picture `yuvj420p`. Others name
        // it `yuv420p` and give it the range `pc`. So the format is
        // compared without its `j`, and the range on its own
        let limited_name = |format: &str| format.replace("yuvj", "yuv");
        let full_range = format.starts_with("yuvj");
        let kept = limited_name(written) == limited_name(format) && (!full_range || range == "pc");
        assert_eq!(
            kept,
            VideoEncoder::Cpu.takes(codec, format),
            "{name} wrote {written}, {range}"
        );
    };

    std::thread::scope(|scope| {
        let check = &check;
        for codec in VideoCodec::ALL {
            for format in formats {
                scope.spawn(move || check(codec, format));
            }
        }
    });
}

/// x265 for HEVC, SVT-AV1 for AV1
fn cpu_encoder(codec: VideoCodec) -> &'static str {
    let encoder = VideoEncoder::Cpu.ffmpeg_encoder(codec);

    encoder.expect("the CPU encodes every codec")
}

/// The encode of `source`, stream 0 of its file, at the fastest preset of
/// `codec`
fn fast_encode(codec: VideoCodec, source: &VideoTrack) -> EncodedTrack<'_> {
    let encode = VideoEncode {
        codec,
        encoder: VideoEncoder::Cpu,
        quality: 30,
        preset: Some(VideoEncoder::Cpu.presets(codec)[0]),
        crop: None,
        scale: None,
        fel: None,
        parallelism: None,
    };

    EncodedTrack::Video {
        stream: 0,
        encode,
        source,
        written_hdr10: None,
        first_frame_shift_nanos: 0,
    }
}

/// The time of each video frame of `file` in milliseconds, the earliest
/// first
fn frame_times(ffprobe: &ToolProgram, file: &Path) -> Vec<i64> {
    let mut args = vec!["-v", "error", "-select_streams", "v:0", "-show_entries"];
    args.extend(["packet=pts_time", "-of", "default=nw=1:nk=1", utf8(file)]);
    let seconds = lines(ffprobe, &args);
    let mut times: Vec<i64> = seconds
        .iter()
        .map(|time| (time.parse::<f64>().unwrap() * 1000.0).round() as i64)
        .collect();
    times.sort_unstable();

    times
}

/// A file whose first frame is at 83 ms is encoded by each video encoder,
/// read as a file and as a feed. Each encoded frame has the time of its
/// source frame
#[test]
fn keeps_the_time_of_each_frame_from_a_file_and_from_a_feed() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("late.mkv");
    hevc_source(&ffmpeg, &[], &["-output_ts_offset", "0.083"], &source);
    let info = probed(&source);
    let video = info.video(0).expect("the source has its video track");
    let times = frame_times(&ffprobe, &source);
    assert_eq!((times.len(), times[0]), (48, 83));
    assert_eq!(info.container.start_secs, Some(0.083));

    for codec in VideoCodec::ALL {
        let track = fast_encode(codec, video);
        let scratch = dir.path().join(format!("{codec}.mkv"));
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 83_000,
            tracks: vec![track],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap_or_else(|e| panic!("{codec}: {e}"));
        assert_eq!(
            frame_times(&ffprobe, &scratch),
            times,
            "{codec} from the file"
        );

        let fed = dir.path().join(format!("{codec}-fed.mkv"));
        let outputs = [EncodeOutput::Stdout {
            tracks: vec![track],
        }];
        let run = ffmpeg
            .blocking_command()
            .args(["-v", "error"])
            .args(encode_args(&EncodeInput::Feed, &outputs))
            .stdin(fs::File::open(&source).unwrap())
            .stdout(fs::File::create(&fed).unwrap())
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{codec} from a feed: {printed}");
        assert_eq!(frame_times(&ffprobe, &fed), times, "{codec} from a feed");
    }
}

/// SVT-AV1 encodes a source at level 1 of parallelism and at a level of
/// its own. It takes the level it is given. It writes the static values it
/// is given in the same option into its first unit. The two streams are
/// the same
#[test]
fn svt_av1_encodes_the_same_stream_at_level_1_as_at_its_own() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.mkv");
    hevc_source(&ffmpeg, &[], &[], &source);
    let info = probed(&source);
    let video = info.video(0).expect("the source has its video track");

    // SVT-AV1 names the level it runs at on stderr, whatever ffmpeg's log
    // level. ffmpeg would only warn of a level SVT-AV1 did not take
    let EncodedTrack::Video { encode, .. } = fast_encode(VideoCodec::Av1, video) else {
        unreachable!("a video encode")
    };
    let level_1 = VideoEncode {
        parallelism: Some(1),
        ..encode
    };
    let mut args: Vec<String> = ["-v", "warning", "-i", utf8(&source), "-map", "0:v:0"]
        .map(str::to_owned)
        .into();
    args.extend(video_encoder_args::encoder_args(level_1, true, None, 0));
    let params = video_encoder_args::cpu_encoder_params(level_1, Some(P3_1000_HDR10), 0);
    args.extend(params.into_iter().flatten());
    let ivf = dir.path().join("lp1.ivf");
    args.extend(["-f", "ivf", utf8(&ivf)].map(str::to_owned));
    let run = ffmpeg.blocking_command().args(&args).output().unwrap();
    let log = String::from_utf8_lossy(&run.stderr);
    assert!(run.status.success(), "{log}");
    assert!(log.contains("Level of Parallelism: 1"), "{log}");
    let mut frames = IvfReader::new(fs::File::open(&ivf).unwrap()).unwrap();
    let first = frames.next_frame().unwrap().expect("a first unit");
    let obus = dovi::obus(&first.unit).unwrap();
    let metadata = obus.iter().filter_map(|obu| obu.metadata().unwrap());
    let types: Vec<u32> = metadata.map(|metadata| metadata.metadata_type).collect();
    for written in [METADATA_TYPE_HDR_MDCV, METADATA_TYPE_HDR_CLL] {
        assert!(types.contains(&written), "{types:?}");
    }

    let packets_at = |parallelism: Option<u8>| {
        let scratch = dir
            .path()
            .join(format!("lp{}.mkv", parallelism.unwrap_or(0)));
        let mut track = fast_encode(VideoCodec::Av1, video);
        if let EncodedTrack::Video { encode, .. } = &mut track {
            encode.parallelism = parallelism;
        }
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![track],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap();

        // an md5 of the video packets alone, which leaves the container's
        // fields out
        let args = [
            "-v",
            "error",
            "-i",
            utf8(&scratch),
            "-map",
            "0:v:0",
            "-c",
            "copy",
        ];
        output(&ffmpeg, &[&args[..], &["-f", "md5", "-"]].concat()).unwrap()
    };
    assert_eq!(packets_at(Some(1)), packets_at(None));
}

/// A PQ source with a mastering display, MaxCLL and MaxFALL and top-left
/// chroma is encoded by each video encoder. The encode declares the colour,
/// the chroma siting and the static values of its source
#[test]
fn keeps_the_colour_and_the_static_hdr_values_of_its_source() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("pq.mkv");
    pq_source(&ffmpeg, &[], &source);
    let info = probed(&source);
    let video = info.video(0).expect("the source has its video track");
    let hdr10 = video.hdr10.expect("the source has its static values");
    assert_eq!((hdr10.max_cll, hdr10.max_fall), (Some(1000), Some(400)));
    assert_eq!(video.color.transfer.as_deref(), Some("smpte2084"));
    assert_eq!(video.chroma_location.as_deref(), Some("topleft"));

    for codec in VideoCodec::ALL {
        let scratch = dir.path().join(format!("{codec}.mkv"));
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![fast_encode(codec, video)],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap_or_else(|e| panic!("{codec}: {e}"));

        let encoded = probed(&scratch);
        let encoded = encoded.video(0).expect("the encode has its video track");
        assert_eq!(encoded.color, video.color, "{codec}");
        assert_eq!(encoded.chroma_location, video.chroma_location, "{codec}");
        let written = encoded.hdr10.expect("the encode has its static values");
        assert_eq!(
            (written.max_cll, written.max_fall, written.max_luminance),
            (hdr10.max_cll, hdr10.max_fall, hdr10.max_luminance),
            "{codec}"
        );
        // AV1 stores the luminance in other units than HEVC
        let (floor, source_floor) = (written.min_luminance.unwrap(), hdr10.min_luminance.unwrap());
        assert!((floor - source_floor).abs() < 0.0001, "{codec}: {floor}");

        // the container's values mask the stream's own in the first
        // frame. The probe reads an AV1 stream's own
        if codec == VideoCodec::Av1 {
            let in_band = encoded.av1_in_band.expect("the probe reads the AV1 stream");
            assert_eq!(in_band.chroma_sample_position, 2, "topleft");
            let values = in_band.hdr10;
            assert_eq!((values.max_cll, values.max_fall), (Some(1000), Some(400)));
            assert!(values.mastering_primaries.is_some() && values.max_luminance.is_some());
        } else {
            assert_eq!(encoded.av1_in_band, None, "{codec}");
            let types = sei_payload_types(&ffmpeg, &scratch);
            assert!(types.contains(&MASTERING_DISPLAY_SEI), "{types:?}");
        }
    }
}

/// The payload type of SMPTE ST 2086's mastering display colour volume
const MASTERING_DISPLAY_SEI: u8 = 137;

/// The payload types of the messages of each SEI prefix NAL in the HEVC
/// stream of `file`
fn sei_payload_types(ffmpeg: &ToolProgram, file: &Path) -> Vec<u8> {
    let args = [
        "-v",
        "error",
        "-i",
        utf8(file),
        "-map",
        "0:v:0",
        "-c",
        "copy",
        "-f",
        "hevc",
        "-",
    ];
    let stream = output(ffmpeg, &args).unwrap_or_else(|e| panic!("{args:?}: {e}"));

    // a start code, 00 00 01, opens each NAL in Annex B. A four-byte one
    // leaves a 0 at the end of the NAL ahead
    let starts: Vec<usize> = (stream.windows(3).enumerate())
        .filter(|(_, bytes)| *bytes == [0, 0, 1])
        .map(|(at, _)| at + 3)
        .collect();
    let mut types = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).map_or(stream.len(), |next| next - 3);
        let nal = &stream[start..end];
        let nal = &nal[..nal
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(0, |at| at + 1)];
        // NAL type 39 is an SEI prefix
        if nal.len() < 2 || (nal[0] >> 1) & 0x3F != 39 {
            continue;
        }
        let unescaped = hevc_parser::utils::clear_start_code_emulation_prevention_3_byte(nal);
        let messages = hevc_parser::hevc::SeiMessage::parse_sei_rbsp(&unescaped).unwrap();
        types.extend(messages.iter().map(|message| message.payload_type));
    }

    types
}

/// A PQ source whose container holds the luminances of a mastering
/// display without its primaries is encoded by each video encoder. x265
/// and SVT-AV1 would write the display with primaries of zeros. No
/// encode's stream holds a display
#[test]
fn an_encode_writes_no_mastering_display_its_source_lacks_a_half_of() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("pq.mkv");
    hevc_source(&ffmpeg, &[PQ_COLOUR], &[], &source);
    let luminances = [
        "--set",
        "max-luminance=1000",
        "--set",
        "min-luminance=0.005",
    ];
    let edit = [&[utf8(&source), "--edit", "track:v1"][..], &luminances].concat();
    let mut mkvpropedit =
        std::process::Command::new(testing::dev_tool("mkvpropedit").unwrap_or_default());
    let edited = mkvpropedit.args(&edit).output().unwrap();
    assert!(edited.status.success(), "{edit:?}: {edited:?}");
    let info = probed(&source);
    let video = info.video(0).expect("the source has its video track");
    let hdr10 = video.hdr10.expect("the container holds the luminances");
    assert_eq!(
        (hdr10.max_luminance, hdr10.mastering_primaries),
        (Some(1000.0), None)
    );

    for codec in VideoCodec::ALL {
        let scratch = dir.path().join(format!("{codec}.mkv"));
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![fast_encode(codec, video)],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap_or_else(|e| panic!("{codec}: {e}"));

        // the probe drops a display whose primaries are 0, so each arm
        // reads the stream itself
        match codec {
            VideoCodec::Hevc => {
                let types = sei_payload_types(&ffmpeg, &scratch);
                assert!(!types.contains(&MASTERING_DISPLAY_SEI), "{types:?}");
            }
            VideoCodec::Av1 => {
                let encoded = probed(&scratch);
                let encoded = encoded.video(0).expect("the encode has its video track");
                let in_band = encoded.av1_in_band.expect("the probe reads the AV1 stream");
                assert_eq!(in_band.hdr10, Hdr10Info::default());
            }
        }
    }
}

/// A video and an audio track of one source are encoded into one output.
/// Each comes out in the codec it was asked in
#[test]
fn encodes_a_video_and_an_audio_track_into_one_output() {
    let (ffmpeg, ffprobe) = (testing::ffmpeg(), testing::ffprobe());
    let dir = tempfile::tempdir().unwrap();
    let (source, scratch) = (dir.path().join("in.mkv"), dir.path().join("scratch.mkv"));
    let picture = "testsrc2=size=128x72:rate=24:duration=2";
    let tone = "sine=frequency=440:duration=2";
    let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", picture];
    args.extend(["-f", "lavfi", "-i", tone, "-c:v", "mpeg4", "-c:a", "ac3"]);
    args.push(utf8(&source));
    output(&ffmpeg, &args).unwrap();
    let info = probed(&source);
    let (video, audio) = (info.video(0).unwrap(), info.audio(1).unwrap());

    let flac = encoded(1, encoding(AudioCodec::Flac, None), audio);
    for codec in VideoCodec::ALL {
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![fast_encode(codec, video), flac],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap_or_else(|e| panic!("{codec}: {e}"));

        let mut args = vec!["-v", "error", "-show_entries", "stream=codec_name"];
        args.extend(["-of", "default=nw=1:nk=1", utf8(&scratch)]);
        assert_eq!(lines(&ffprobe, &args), [codec.probe_name(), "flac"]);
    }
}

/// Runs with mkvmerge in tools/. The stream of the source declares no
/// colour, and its container declares a PQ picture. Each video encoder
/// writes a stream that declares the container's colour
#[test]
fn writes_the_colour_only_the_container_declares_into_the_stream() {
    let ffmpeg = testing::ffmpeg();
    let Some(mkvmerge) = testing::dev_tool("mkvmerge") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let (bare, source) = (dir.path().join("bare.hevc"), dir.path().join("in.mkv"));
    hevc_source(&ffmpeg, &[], &["-f", "hevc"], &bare);
    let mut args = vec!["-q", "-o", utf8(&source)];
    args.extend(["--colour-matrix-coefficients", "0:9"]);
    args.extend(["--colour-transfer-characteristics", "0:16"]);
    args.extend(["--colour-primaries", "0:9", utf8(&bare)]);
    run_mkvmerge(&mkvmerge, &args);

    let info = probed(&source);
    let video = info.video(0).expect("the source has its video track");
    let frame = video.bitstream.as_ref().expect("its first frame was read");
    assert_eq!(video.color.transfer.as_deref(), Some("smpte2084"));
    assert_eq!(frame.color.transfer, None, "the stream declares no colour");

    for codec in VideoCodec::ALL {
        let scratch = dir.path().join(format!("{codec}.mkv"));
        let outputs = [EncodeOutput::Scratch {
            path: &scratch,
            offset_micros: 0,
            tracks: vec![fast_encode(codec, video)],
        }];
        run_encode(&ffmpeg, &source, &outputs).unwrap_or_else(|e| panic!("{codec}: {e}"));

        let encoded = probed(&scratch);
        let encoded = encoded.video(0).expect("the encode has its video track");
        let frame = encoded
            .bitstream
            .as_ref()
            .expect("its first frame was read");
        assert_eq!(frame.color, video.color, "{codec}");
    }
}

/// An x265 stream that declares no chroma siting stands in for a GPU
/// encoder's, in Matroska and bare. The options a GPU encode gets write the
/// source's siting into the stream. The first frame then decodes with it,
/// from the CodecPrivate of the Matroska file and from the parameter sets
/// of the bare stream
#[test]
fn writes_the_sources_siting_into_a_gpu_encodes_stream() {
    let ffmpeg = testing::ffmpeg();
    let dir = tempfile::tempdir().unwrap();
    let frame_siting = |video: &VideoTrack| {
        let frame = video.bitstream.as_ref();
        frame.and_then(|frame| frame.chroma_location.clone())
    };

    for (extension, format) in [("mkv", "matroska"), ("hevc", "hevc")] {
        let unsited = dir.path().join(format!("unsited.{extension}"));
        hevc_source(&ffmpeg, &[], &["-f", format], &unsited);
        let info = probed(&unsited);
        let video = info.video(0).expect("the source has its video track");
        assert_ne!(frame_siting(video).as_deref(), Some("topleft"));

        // the source's probe, as if its container declared topleft
        let source = VideoTrack {
            chroma_location: Some("topleft".to_owned()),
            ..video.clone()
        };
        let options = video_encoder_args::stream_metadata_args(nvenc_encode(), &source, 0);
        let sited = dir.path().join(format!("sited.{extension}"));
        let mut args = vec!["-v", "error", "-y", "-i", utf8(&unsited), "-map", "0:0"];
        args.extend(["-c:v:0", "copy"]);
        args.extend(options.iter().map(String::as_str));
        args.extend(["-f", format, utf8(&sited)]);
        output(&ffmpeg, &args).unwrap_or_else(|e| panic!("{format}: {e}"));
        let info = probed(&sited);
        let sited = info.video(0).expect("the copy has its video track");
        assert_eq!(frame_siting(sited).as_deref(), Some("topleft"), "{format}");
    }
}
